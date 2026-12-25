//! Una casella di tipo "rele": i suoi calendari arrivano dal servizio di comunicazione, con la chiave dell'agente, e l'agente non chiede
//! nessun token. Con il PC spento la casella va in errore da sola e tiene gli eventi dell'ultima lettura.

mod comune;

use comune::chiedi;
use oe_agente::diretto::{GestoreToken, OpzioniToken};
use oe_agente::fonte::{Adesso, Livello, Registro};
use oe_agente::http::servi;
use oe_agente::rele::Rele;
use oe_agente::server::{Agente, OpzioniAgente, carica_fonti, contesto_di};
use oe_nucleo::json::Json;
use oe_rete::trasporto::prova::{TrasportoFinto, json};
use oe_rete::trasporto::{ErroreRete, Trasporto};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use tokio::net::TcpListener;
use tokio::task::LocalSet;

const CHIAVE: &str = "segreto-prova";

#[test]
fn la_chiave_non_va_ovunque() {
    let t = || -> Rc<dyn Trasporto> { TrasportoFinto::nuovo() };
    for ok in ["http://communication-mcp:8190", "http://127.0.0.1:8190/", "https://mcp.example.com"] {
        assert!(Rele::nuovo(ok, CHIAVE, t()).is_ok(), "{ok}");
    }
    for no in ["", "communication-mcp", "http://mcp.example.com", "ftp://communication-mcp", "http://10.0.0.1"] {
        assert!(Rele::nuovo(no, CHIAVE, t()).is_err(), "{no}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legge_i_calendari_per_rele() {
    LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!("rele-{}-{}", std::process::id(), oe_agente::fonte::adesso_vero()));
            std::fs::create_dir_all(&dir).unwrap();
            let fonti_file = dir.join("fonti.json");
            std::fs::write(&fonti_file, r#"[{"tipo":"rele","id":"rele::mario@zeta.example","nome":"Zeta","account":"Mario@Zeta.example"}]"#).unwrap();
            let spento = Rc::new(Cell::new(false));
            let s2 = spento.clone();
            let finto = TrasportoFinto::con_funzione(move |r| {
                if r.url != "http://communication-mcp:8190/relay/calendar" {
                    return Err(ErroreRete::Rete(format!("URL inatteso: {}", r.url)));
                }
                if s2.get() {
                    return Ok(json(503, r#"{"errore":"il PC della casella è spento o non collegato"}"#));
                }
                let b = Json::analizza(&String::from_utf8_lossy(r.corpo.as_deref().unwrap_or_default())).unwrap();
                assert_eq!(b["account"].as_str(), Some("mario@zeta.example"));
                let p = b["path"].as_str().unwrap();
                if p.starts_with("me/calendars?") {
                    return Ok(json(200, r#"{"value":[{"Id":"k1","Name":"Calendar","IsDefaultCalendar":true}]}"#));
                }
                assert!(p.starts_with("me/calendars/k1/calendarview?startDateTime="), "{p}");
                assert_eq!(b["prefer"].as_str(), Some("outlook.timezone=\"Europe/Rome\""));
                Ok(json(
                    200,
                    r#"{"value":[{"Id":"e1","Subject":"Riunione","Start":{"DateTime":"2026-12-28T10:00:00.0000000","TimeZone":"Europe/Rome"},"End":{"DateTime":"2026-12-28T11:00:00.0000000","TimeZone":"Europe/Rome"},"IsAllDay":false,"IsCancelled":false,"ShowAs":"Busy"}]}"#,
                ))
            });
            let trasporto: Rc<dyn Trasporto> = finto.clone();
            let ora = Rc::new(Cell::new("2026-12-25T10:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond()));
            let o2 = ora.clone();
            let adesso: Adesso = Rc::new(move || o2.get());
            let righe: Rc<RefCell<Vec<String>>> = Rc::default();
            let r2 = righe.clone();
            let registro: Registro = Rc::new(move |_: Livello, t: &str| r2.borrow_mut().push(t.to_string()));
            let tokens_file = dir.join("tokens.json");
            std::fs::write(&tokens_file, r#"{"accounts":{}}"#).unwrap();
            let gestore = Rc::new(GestoreToken::nuovo(tokens_file, OpzioniToken { token_posta: None, adesso: Some(adesso.clone()), trasporto: trasporto.clone(), strict: false }));
            let mut ctx = contesto_di(dir.join("accessi.json"), "Europe/Rome", Some(adesso.clone()), Some(registro.clone()));
            ctx.tokens = Some(gestore.clone());

            // senza RELE_URL la casella si salta, l'agente parte
            assert!(carica_fonti(&fonti_file, &dir.join("nessun-db"), &ctx).unwrap().is_empty());
            assert!(righe.borrow()[0].starts_with("RELE_URL mancante"));

            ctx.rele = Some(Rc::new(Rele::nuovo("http://communication-mcp:8190/", CHIAVE, trasporto).unwrap()));
            let fonti = carica_fonti(&fonti_file, &dir.join("nessun-db"), &ctx).unwrap();
            let mut o = OpzioniAgente::nuove(CHIAVE, fonti, dir.join("nessun-battito.json"), "Europe/Rome");
            o.adesso = adesso;
            o.registro = registro;
            o.tokens = Some(gestore);
            o.ultime_letture = Some(dir.join("ultime.json"));
            let ascolto = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let porta = ascolto.local_addr().unwrap().port();
            tokio::task::spawn_local(servi(ascolto, Rc::new(Agente::nuovo(o))));
            let get = |p: &'static str| async move {
                let (stato, testo) = chiedi(porta, "GET", p, Some(CHIAVE), None).await;
                assert_eq!(stato, 200, "{testo}");
                Json::analizza(&testo).unwrap()
            };

            let eventi = "/api/eventi?inizio=2026-12-28T00:00:00&fine=2026-12-29T00:00:00";
            let e = get(eventi).await;
            assert_eq!(e["eventi"][0]["title"].as_str(), Some("Riunione"), "{}", e.in_js());
            assert_eq!((e["eventi"][0]["start"].as_str(), e["eventi"][0]["account"].as_str()), (Some("2026-12-28T10:00:00"), Some("mario@zeta.example")));
            for r in finto.richieste() {
                assert_eq!(r.intestazioni.primo("authorization"), Some("Bearer segreto-prova"));
                assert!(!r.segui_redirect);
            }
            // l'accesso non è di qui: niente da rifare dalla pagina, e la posta non la elenca come sua
            let c = get("/api/auth/stato").await["caselle"][0].clone();
            assert_eq!((c["configurato"].clone(), c["scaduto"].clone(), c["stato"].as_str()), (Json::Bool(true), Json::Bool(false), Some("ok")));
            assert_eq!(get("/api/communication/accounts").await["accounts"].as_arr().map(Vec::len), Some(0));

            // il PC spento: la casella lo dice, e gli eventi dell'ultima lettura restano
            spento.set(true);
            ora.set(ora.get() + 60_000);
            let e = get(eventi).await;
            assert_eq!(e["eventi"][0]["title"].as_str(), Some("Riunione"), "{}", e.in_js());
            let c = get("/api/auth/stato").await["caselle"][0].clone();
            assert_eq!((c["stato"].as_str(), c["msg"].as_str(), c["scaduto"].clone()), (Some("errore"), Some("il PC della casella è spento o non collegato"), Json::Bool(false)));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}
