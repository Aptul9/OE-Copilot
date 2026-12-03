//! /api/chiamate-preparate: le riunioni segnate con "Prepara call" (prepara_chiamata in api.rs), come le legge Everflow per preparare la
//! chat prima della call (era lib/core/chiamate.ts). Entra solo chi ha AGENTE_CHIAVE (Bearer, confronto in tempo costante) e mai una
//! pagina web (una richiesta con Origin si rifiuta). Parametri: da e a, date e ore ISO, al più 31 giorni.

use crate::auth::rotte::intestazione;
use crate::caselle::{titolo_base, Ev, ANNULLATO_RE};
use crate::eventi::{raccogli, tutti_accesi};
use crate::fuso::{iso, istante, naive_locale, parse_bound, pezzi_utc, piu_giorni, Naive};
use crate::py::{js_trim, py_bool, string_js, Esito};
use crate::stato::load_config;
use crate::web::Resp;
use oe_nucleo::json::Json;
use oe_nucleo::ogg;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const GIORNO: i64 = 86_400_000;
const GIORNI_MAX: i64 = 31;
/// I campi della voce che l'evento letto adesso aggiorna: una riunione spostata porta l'orario e il titolo nuovi.
const CAMPI_EVENTO: [&str; 10] = ["title", "start", "end", "account", "alias", "calendar", "organizer", "organizer_email", "online_url", "web_link"];
const NC: [(&str, &str); 1] = [("cache-control", "no-store")];

/// Bearer con AGENTE_CHIAVE, mai MCP_TOKEN; senza chiave configurata non entra nessuno.
fn chiave_valida(autorizzazione: Option<&str>) -> bool {
    static BEARER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^Bearer\s+(\S+)\s*$").expect("fissa"));
    let segreto = crate::config::agente_chiave();
    let (false, Some(a)) = (segreto.is_empty(), autorizzazione) else { return false };
    let Some(c) = BEARER.captures(a) else { return false };
    let (x, y) = (c[1].as_bytes(), segreto.as_bytes());
    x.len() == y.len() && x.iter().zip(y).fold(0u8, |d, (p, q)| d | (p ^ q)) == 0
}

pub struct Intervallo {
    pub da: Naive,
    pub a: Naive,
}

/// `da` e `a`, date e ore ISO (con lo scarto, o in ora di Roma): `a` dopo `da`, al più 31 giorni.
pub fn leggi_intervallo(q: &url::Url) -> Result<Intervallo, String> {
    let primo = |k: &str| q.query_pairs().find(|(x, _)| x == k).map(|(_, v)| v.into_owned()).filter(|v| !v.is_empty());
    let illeggibile = || "da, a: servono due date e ore ISO".to_string();
    let (Some(da), Some(a)) = (primo("da"), primo("a")) else { return Err(illeggibile()) };
    let (Ok(inizio), Ok(fine)) = (parse_bound(&da), parse_bound(&a)) else { return Err(illeggibile()) };
    let durata = istante(&fine) - istante(&inizio);
    if durata <= 0 || durata > GIORNI_MAX * GIORNO {
        return Err(format!("a: dopo da, al più {GIORNI_MAX} giorni"));
    }
    Ok(Intervallo { da: inizio, a: fine })
}

/// L'istante di un orario dell'evento o della voce (con lo scarto, o in ora di Roma); None se non si legge.
fn ms_di(v: Option<&Json>) -> Option<i64> {
    naive_locale(v.and_then(Json::as_str).unwrap_or("")).ok().map(|n| istante(&n))
}

fn utc(ms: Option<i64>) -> Json {
    match ms {
        Some(ms) => {
            let (a, m, g, h, mi, s) = pezzi_utc(ms);
            Json::Str(format!("{a:04}-{m:02}-{g:02}T{h:02}:{mi:02}:{s:02}Z"))
        }
        None => Json::Null,
    }
}

/// Il titolo con cui si riconoscono due copie della stessa riunione, come in senza_doppioni: senza FW/RE, in minuscolo.
fn titolo_copia(v: Option<&Json>) -> String {
    let t = if py_bool(v) { string_js(v) } else { String::new() };
    titolo_base(js_trim(&t)).to_lowercase()
}

/// Le voci segnate dell'intervallo: quelle con l'inizio segnato da un giorno prima di `da` fino ad `a`, o il cui evento comincia adesso fra
/// `da` e `a`. Si legge da un giorno prima, così si ritrova anche la riunione appena prima di `da`. Una voce il cui id non c'è più segue
/// un'altra copia della stessa riunione (stesso titolo, stessi orari), purché nessuna copia sia segnata da sé: la stessa riunione arriva da
/// più caselle, e la lettura può tenerne una diversa da quella segnata. `sparita` solo se tutte le sorgenti hanno risposto: l'evento non
/// c'è più, o è annullato; altrimenti `parziale`.
pub async fn chiamate_preparate(i: &Intervallo) -> Esito<Json> {
    let cfg = load_config()?;
    let primo = piu_giorni(&i.da, -1);
    let mut copia = tutti_accesi(&cfg);
    let (eventi, errori, meta) = raccogli(&mut copia, &iso(&primo), &iso(&i.a), false, true).await?;
    let completo = errori.is_empty() && !py_bool(meta.get("outlook_starting")) && !py_bool(meta.get("stale"));
    let mut per_id: HashMap<&str, &Ev> = HashMap::new();
    for e in &eventi {
        if let Some(id) = e.get("id").and_then(Json::as_str) {
            per_id.entry(id).or_insert(e);
        }
    }
    let (primo_ms, da_ms, a_ms) = (istante(&primo), istante(&i.da), istante(&i.a));
    let dentro = |ms: Option<i64>, da: i64| ms.is_some_and(|m| m >= da && m <= a_ms);
    let voci = crate::py::lista(cfg.get("chiamate_preparate"));
    let segnati: HashSet<&str> = voci.iter().filter_map(|v| v.get("id").and_then(Json::as_str)).collect();
    let mut chiamate = Vec::new();
    for v in voci {
        let Json::Obj(v) = v else { continue };
        let copia = || {
            let (titolo, inizio, fine) = (titolo_copia(v.get("title")), ms_di(v.get("start")), ms_di(v.get("end")));
            inizio?;
            let copie: Vec<&Ev> = eventi.iter().filter(|e| titolo_copia(e.get("title")) == titolo && ms_di(e.get("start")) == inizio && ms_di(e.get("end")) == fine).collect();
            let segnata = |e: &&Ev| e.get("id").and_then(Json::as_str).is_some_and(|id| segnati.contains(id));
            if copie.iter().any(segnata) {
                return None;
            }
            copie.first().copied()
        };
        let ev = v.get("id").and_then(Json::as_str).and_then(|id| per_id.get(id)).copied().or_else(copia);
        if !dentro(ms_di(v.get("start")), primo_ms) && !dentro(ev.and_then(|e| ms_di(e.get("start"))), da_ms) {
            continue;
        }
        let mut voce = v.clone();
        if let Some(e) = ev {
            for k in CAMPI_EVENTO {
                if let Some(x) = e.get(k) {
                    voce.insert(k, x.clone());
                }
            }
        }
        let (inizio, fine) = (utc(ms_di(voce.get("start"))), utc(ms_di(voce.get("end"))));
        voce.insert("inizio_utc", inizio);
        voce.insert("fine_utc", fine);
        let annullata = ev.is_some_and(|e| ANNULLATO_RE.is_match(&if py_bool(e.get("title")) { string_js(e.get("title")) } else { String::new() }));
        voce.insert("sparita", completo && (ev.is_none() || annullata));
        voce.insert("parziale", !completo);
        chiamate.push(Json::Obj(voce));
    }
    Ok(ogg! { "completo": completo, "chiamate": Json::Arr(chiamate) })
}

/// GET /api/chiamate-preparate
pub async fn get(metodo: &str, intestazioni: &[(String, String)], url: &url::Url) -> Resp {
    if metodo != "GET" {
        return Resp::vuota(405, &[("allow", "GET"), ("cache-control", "no-store")]);
    }
    if intestazioni.iter().any(|(k, _)| k == "origin") {
        return Resp::json(403, &ogg! { "error": "Richieste da pagine web non ammesse" }, &NC);
    }
    if !chiave_valida(intestazione(intestazioni, "authorization").as_deref()) {
        return Resp::json(401, &ogg! { "error": "Missing or invalid Bearer token" }, &[("www-authenticate", "Bearer realm=\"oe-copilot\""), ("cache-control", "no-store")]);
    }
    let i = match leggi_intervallo(url) {
        Ok(i) => i,
        Err(e) => return Resp::json(400, &ogg! { "error": e }, &NC),
    };
    match chiamate_preparate(&i).await {
        Ok(j) => Resp::json(200, &j, &NC),
        Err(e) => {
            eprintln!("chiamate-preparate: eccezione {}: {}", e.nome(), e.messaggio());
            Resp::json(502, &ogg! { "error": "Calendari non leggibili" }, &NC)
        }
    }
}

#[cfg(test)]
mod prove {
    use super::*;

    #[test]
    fn la_chiave() {
        crate::config::imposta_per_prova("AGENTE_CHIAVE", Some("chiave-lunga"));
        crate::config::imposta_per_prova("MCP_TOKEN", Some("token-mcp"));
        assert!(chiave_valida(Some("Bearer chiave-lunga")));
        assert!(chiave_valida(Some("bearer   chiave-lunga  ")));
        assert!(!chiave_valida(Some("Bearer token-mcp")));
        assert!(!chiave_valida(Some("Bearer chiave-lung")));
        assert!(!chiave_valida(None));
        crate::config::imposta_per_prova("AGENTE_CHIAVE", Some(""));
        assert!(!chiave_valida(Some("Bearer ")));
        crate::config::azzera_prova();
    }

    #[test]
    fn gli_orari_in_utc() {
        assert_eq!(utc(ms_di(Some(&Json::Str("2026-10-13T11:00:00".into())))).as_str(), Some("2026-10-13T09:00:00Z"));
        assert_eq!(utc(ms_di(Some(&Json::Str("2026-12-01T11:00:00".into())))).as_str(), Some("2026-12-01T10:00:00Z"));
        assert_eq!(utc(ms_di(Some(&Json::Str("2026-10-13T07:00:00.000Z".into())))).as_str(), Some("2026-10-13T07:00:00Z"));
        assert!(utc(ms_di(Some(&Json::Str("domani".into())))).is_null());
    }
}
