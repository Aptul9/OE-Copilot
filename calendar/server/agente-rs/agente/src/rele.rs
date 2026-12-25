//! I calendari di una casella il cui accesso Microsoft sta solo su un PC con il relay di Teams (tipo "rele" in fonti.json): la lettura
//! la fa quel PC con il suo token, e qui arriva solo la risposta di Outlook. Ci si arriva dal servizio di comunicazione (`mcp`,
//! `POST /relay/calendar`), che sta sulla stessa rete e conosce la chiave dell'agente: nessun token della casella passa di qui.

use oe_nucleo::json::Json;
use oe_nucleo::ogg;
use oe_rete::js::stringa_di;
use oe_rete::outlook_rest::OUTLOOK_REST;
use oe_rete::trasporto::{ErroreRete, Richiesta, Trasporto};
use std::rc::Rc;
use std::time::Duration;

const MAX_RISPOSTA: usize = 8 * 1024 * 1024;
/// Il servizio di comunicazione aspetta il PC 25 secondi.
const ATTESA: Duration = Duration::from_secs(30);

pub struct Rele {
    url: String,
    chiave: String,
    trasporto: Rc<dyn Trasporto>,
}

impl Rele {
    /// `url`: l'indirizzo del servizio di comunicazione (RELE_URL). La chiave viaggia solo in https o sulla rete dei container: http va
    /// bene per questa macchina e per un nome senza punti.
    pub fn nuovo(url: &str, chiave: &str, trasporto: Rc<dyn Trasporto>) -> Result<Self, String> {
        let u = url::Url::parse(url.trim()).map_err(|_| "RELE_URL non è un indirizzo".to_string())?;
        let host = u.host_str().unwrap_or_default();
        let interno = host == "127.0.0.1" || (!host.is_empty() && !host.contains(['.', ':']));
        if u.scheme() != "https" && !(u.scheme() == "http" && interno) {
            return Err("RELE_URL deve essere https, o http verso un container".to_string());
        }
        Ok(Rele { url: format!("{}/relay/calendar", u.as_str().trim_end_matches('/')), chiave: chiave.to_string(), trasporto })
    }

    /// Una lettura di calendario: `indirizzo` è quello intero di Outlook, come per le altre caselle. L'errore è un testo da mostrare.
    pub async fn leggi(&self, account: &str, indirizzo: &str, prefer: Option<&str>) -> Result<Json, String> {
        let percorso = indirizzo.strip_prefix(OUTLOOK_REST).map(|p| p.trim_start_matches('/')).ok_or("indirizzo non di Outlook")?;
        let mut corpo = ogg! { "account": account, "path": percorso };
        if let (Json::Obj(m), Some(p)) = (&mut corpo, prefer) {
            m.insert("prefer", p);
        }
        let r = Richiesta::post(&self.url, corpo.in_js())
            .intestazione("Authorization", format!("Bearer {}", self.chiave))
            .intestazione("Content-Type", "application/json")
            .senza_redirect()
            .scadenza(ATTESA)
            .max_byte(Some(MAX_RISPOSTA));
        let r = self.trasporto.invia(r).await.map_err(|e| match e {
            ErroreRete::Timeout => "il PC della casella non ha risposto in tempo".to_string(),
            _ => "il servizio di comunicazione non risponde".to_string(),
        })?;
        let testo = r.testo().map_err(|e| e.to_string())?;
        let dati = Json::analizza(&testo).ok();
        if r.stato != 200 {
            let motivo = dati.as_ref().and_then(|d| d.get("errore")).filter(|e| !e.is_null()).map(stringa_di);
            return Err(motivo.unwrap_or_else(|| format!("servizio di comunicazione HTTP {}", r.stato)));
        }
        dati.ok_or_else(|| "risposta senza JSON".to_string())
    }
}
