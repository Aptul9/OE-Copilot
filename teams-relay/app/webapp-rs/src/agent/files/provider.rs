//! The delegated provider of the gate: the account's own Teams sign-in, redeemed for Graph as Teams web does when it sends
//! a file. A refusal is a reason, never a sign-out.

use super::grant::{Authorized, Delegated};
use super::{FR, FileFail, Reason};
use crate::agent::token::{GRAPH, Token};
use crate::agent::{claims, text_of, warn};
use serde_json::Value;

pub struct TeamsSignIn<'a>(pub &'a Token);

impl Delegated for TeamsSignIn<'_> {
    async fn authorized(&self) -> FR<Authorized> {
        let token = self.0.access_token(GRAPH).await.map_err(|e| {
            warn("files", &text_of(&e), &[]);
            FileFail::new(Reason::NoGrant, "scope")
        })?;
        let c = claims(&token);
        let text = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Ok(Authorized {
            tenant: text("tid"),
            client: text("appid"),
            oid: text("oid"),
            scopes: text("scp").split_whitespace().map(String::from).collect(),
            token,
        })
    }
}
