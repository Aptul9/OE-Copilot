//! The calls flagged with "Prepara call" on the OE Copilot calendar, for Everflow (everflow.rs): GET
//! /api/chiamate-preparate on the calendar gateway with the agent key (OUTLOOK_MCP_BROKER_KEY, the gateway's
//! AGENTE_CHIAVE). The key goes to that one address only: no redirects.

use crate::{Error, Result, http_client};
use std::time::Duration;
use url::Url;

/// The calendar gateway on the container network, when OUTLOOK_MCP_CALENDAR_URL is unset.
pub const DEFAULT_URL: &str = "http://gateway:3000";

pub struct Calls {
    base: Url,
    key: String,
}

impl Calls {
    /// OUTLOOK_MCP_CALENDAR_URL, DEFAULT_URL when unset: https, or http on localhost or a container name.
    pub fn new(url: Option<&str>, key: &str) -> std::result::Result<Self, String> {
        let raw = url.map(str::trim).filter(|u| !u.is_empty()).unwrap_or(DEFAULT_URL);
        let base = crate::url::backend_url(raw)
            .ok_or("OUTLOOK_MCP_CALENDAR_URL must be https, or http on localhost or a container service name, without credentials, query or fragment")?;
        Ok(Calls { base, key: key.to_string() })
    }

    /// The gateway's status and body as text, at most `max_bytes`. The gateway checks the range itself.
    pub async fn prepared(&self, from: &str, to: &str, max_bytes: usize) -> Result<(u16, String)> {
        let mut url = self.base.join("/api/chiamate-preparate").map_err(|_| Error::provider("url"))?;
        url.query_pairs_mut().append_pair("da", from).append_pair("a", to);
        let r = http_client()
            .get(url)
            .header("Authorization", format!("Bearer {}", self.key))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| Error::provider(format!("calendar gateway: {e}")))?;
        let status = r.status().as_u16();
        Ok((status, crate::text_body(r, max_bytes).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address() {
        assert_eq!(Calls::new(None, "k").unwrap().base.as_str(), "http://gateway:3000/");
        assert_eq!(Calls::new(Some("  "), "k").unwrap().base.as_str(), "http://gateway:3000/");
        assert!(Calls::new(Some("https://oe.example.com"), "k").is_ok());
        assert!(Calls::new(Some("http://oe.example.com"), "k").is_err());
        assert!(Calls::new(Some("http://gateway:3000/?x=1"), "k").is_err());
    }
}
