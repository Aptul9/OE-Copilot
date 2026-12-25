//! /api/mail/*: the mailboxes the relays serve (mailhub.rs), for the communication service of the same host. Bearer
//! MCP_TOKEN like /mcp, and only from inside the container network: a request that came through Caddy, which names its
//! client in X-Forwarded-For, does not find it (Caddy itself answers 404 too, caddy/Caddyfile).
//!   GET  /api/mail/accounts  {"accounts":[{"address","slot","online","status","message"}]}
//!   POST /api/mail/request   {"account","method","path","headers"?,"body"?|"bytes"?}: 200 with Outlook's body as it is
//!                            and its status in x-mail-status; no answer of Outlook: {"code","error"} with another status

use crate::mailhub::{self, MAX_BODY};
use crate::route;
use crate::server::Route;
use crate::web::{Error, Req, Res, bytes, http, json, json_with};
use serde_json::json;

pub fn routes() -> Vec<Route> {
    vec![route!("GET", "/api/mail/accounts", accounts), route!("POST", "/api/mail/request", request)]
}

/// The administrator of .env, whose mailboxes these are.
fn caller(req: &Req) -> Res<String> {
    let outside = ["x-forwarded-for", "x-forwarded-host", "forwarded", "origin", "cookie"].iter().any(|h| req.headers.contains_key(*h));
    if outside || crate::config::mcp_token().is_empty() {
        return http(404, "Not found");
    }
    if !crate::mcp::token_matches(req.header("authorization").as_deref()) {
        return Err(Error::Http(401, "Missing or wrong token".into(), vec![("WWW-Authenticate".into(), "Bearer realm=\"teamsrelay\"".into())]));
    }
    crate::mcp::mcp_user_id()?.map_or_else(|| http(503, "The administrator of .env does not exist"), Ok)
}

async fn accounts(req: Req) -> Res {
    let user = caller(&req)?;
    json(json!({ "accounts": mailhub::mailboxes(&user)? }))
}

async fn request(req: Req) -> Res {
    let user = caller(&req)?;
    if req.body.len() > MAX_BODY * 2 {
        return http(413, "Body too large");
    }
    let r = req.json()?;
    let account = r.get("account").and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(match mailhub::request(&user, &account, &r).await? {
        Ok(a) => {
            let mut h = vec![("x-mail-status", a.status.to_string()), ("cache-control", "no-store".into())];
            h.push(("content-type", if a.content_type.is_empty() { "application/octet-stream".into() } else { a.content_type }));
            if !a.retry_after.is_empty() {
                h.push(("x-mail-retry-after", a.retry_after));
            }
            bytes(200, &h, a.body)
        }
        Err(e) => json_with(e.status, &json!({ "code": e.code, "error": e.message })),
    })
}
