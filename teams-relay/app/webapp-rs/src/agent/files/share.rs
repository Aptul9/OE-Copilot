//! The people a chat file is shared with and the link that shares it. The members are read from Teams at send time; the
//! link is a `users` view link granted to exactly them, and the permissions of the item are read back and must show that
//! link, those members and nothing broader. Every Graph request goes out under a fixed label and ends by the deadline, and
//! an error holds a status or a fixed word, never a URL, a link or a body.

use super::drive::Uploaded;
use super::identity::guid;
use super::{FR, FileFail, Reason};
use crate::agent::api::Api;
use crate::agent::http::{Http, send_labeled};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const GRAPH: &str = "https://graph.microsoft.com/v1.0";

/// The most people a file is shared with.
pub const MAX_RECIPIENTS: usize = 50;

const NOTES: &str = "48:notes";
const ORGID: &str = "8:orgid:";
const CALL: Duration = Duration::from_secs(15);

fn recipients(detail: &str) -> FileFail {
    FileFail::new(Reason::Recipients, detail)
}

fn denied(detail: impl Into<String>) -> FileFail {
    FileFail::new(Reason::ShareDenied, detail)
}

/// The object ids (lower case, sorted) of the other people of a chat; none for the chat with oneself. A member that is not
/// `8:orgid:<guid>`, a list that lacks the account itself (a truncated list is not the whole chat), no other member, or more
/// than 50 others is `recipients`.
pub fn recipients_of(chat_id: &str, members: &[String], me_oid: &str) -> FR<Vec<String>> {
    if chat_id == NOTES {
        return Ok(vec![]);
    }
    let me = guid(me_oid).ok_or_else(|| recipients("account"))?;
    let mut others = BTreeSet::new();
    let mut listed = false;
    for m in members {
        let oid = match m.get(..ORGID.len()) {
            Some(p) if p.eq_ignore_ascii_case(ORGID) => guid(&m[ORGID.len()..]),
            _ => None,
        };
        let oid = oid.ok_or_else(|| recipients("member"))?;
        if oid == me {
            listed = true;
        } else {
            others.insert(oid);
        }
    }
    if !listed {
        return Err(recipients("self"));
    }
    if others.is_empty() || others.len() > MAX_RECIPIENTS {
        return Err(recipients("count"));
    }
    Ok(others.into_iter().collect())
}

/// The members of a chat of the aggregator: every `mri`, and a member count that agrees with the list when the chat states one.
fn members_of(chat: &Value) -> FR<Vec<String>> {
    let list = chat.get("members").and_then(Value::as_array).ok_or_else(|| recipients("members"))?;
    let mris: Vec<String> = list.iter().filter_map(|m| m.get("mri").and_then(Value::as_str)).map(String::from).collect();
    if mris.len() != list.len() {
        return Err(recipients("members"));
    }
    let stated = chat.get("membershipSummary").map(|s| s.get("totalMemberCount").and_then(Value::as_u64));
    if stated.is_some_and(|total| total != Some(mris.len() as u64)) {
        return Err(recipients("partial"));
    }
    Ok(mris)
}

/// The recipients of a chat now: the chat list is read again and the members of this chat taken from that answer.
pub async fn current_recipients(api: &Api, chat_id: &str, me_oid: &str) -> FR<Vec<String>> {
    if chat_id == NOTES {
        return Ok(vec![]);
    }
    let chats = api.chats().await.map_err(|_| recipients("chat-list"))?;
    let mut found = chats.iter().filter(|c| c.get("id").and_then(Value::as_str) == Some(chat_id));
    let (Some(chat), None) = (found.next(), found.next()) else { return Err(recipients("chat")) };
    recipients_of(chat_id, &members_of(chat)?, me_oid)
}

/// The id of a sharing URL in the `/shares` path: `u!` and its base64url, no padding.
pub fn share_id(url: &str) -> String {
    format!("u!{}", URL_SAFE_NO_PAD.encode(url.as_bytes()))
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'!' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn left(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

/// One Graph request that ends by 15 s or the deadline, whichever is first, even if the transport never answers; the
/// answer is a JSON body of a success status.
async fn call(http: &Http, token: &str, label: &'static str, method: &'static str, url: &str, body: Option<&Value>, deadline: Instant) -> FR<Value> {
    let limit = CALL.min(left(deadline).ok_or_else(|| denied("deadline"))?);
    let mut headers = vec![("Accept", "application/json".to_string()), ("Authorization", format!("Bearer {token}"))];
    if body.is_some() {
        headers.push(("Content-Type", "application/json".to_string()));
    }
    let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let sent = tokio::time::timeout(limit, send_labeled(http, label, method, url, headers, bytes, limit.as_millis().max(1) as u64)).await;
    let answer = match sent {
        Ok(Ok(r)) => r,
        _ if left(deadline).is_none() => return Err(denied("deadline")),
        _ => return Err(denied("network")),
    };
    if !answer.ok() {
        return Err(denied(format!("status {}", answer.status)));
    }
    serde_json::from_slice(&answer.body).map_err(|_| denied("shape"))
}

/// Whether a JSON list is exactly this one role.
fn only(roles: &Value, role: &str) -> bool {
    roles.as_array().is_some_and(|a| a.len() == 1 && a[0].as_str() == Some(role))
}

fn is_https(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some() && u.username().is_empty() && u.password().is_none())
}

/// The link `createLink` made: its URL and the id of its permission when the answer gave one.
struct Made {
    url: String,
    id: Option<String>,
}

fn made(j: &Value) -> FR<Made> {
    let link = j.get("link").filter(|l| l.is_object()).ok_or_else(|| denied("shape"))?;
    if link.get("scope").and_then(Value::as_str) != Some("users") {
        return Err(denied("scope"));
    }
    if link.get("type").and_then(Value::as_str) != Some("view") || j.get("roles").is_some_and(|r| !only(r, "read")) {
        return Err(denied("type"));
    }
    let url = link.get("webUrl").and_then(Value::as_str).filter(|u| is_https(u)).ok_or_else(|| denied("link"))?;
    Ok(Made { url: url.to_string(), id: j.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()).map(String::from) })
}

/// The grant answer must hold no link of another scope than `users`.
fn grant_ok(j: &Value) -> FR<()> {
    if !j.is_object() {
        return Err(denied("shape"));
    }
    let listed: Vec<&Value> = match j.get("value") {
        None => vec![],
        Some(Value::Array(a)) => a.iter().collect(),
        Some(_) => return Err(denied("shape")),
    };
    for p in std::iter::once(j).chain(listed) {
        let link = p.get("link").filter(|l| !l.is_null());
        if link.is_some_and(|l| l.get("scope").and_then(Value::as_str) != Some("users")) {
            return Err(denied("scope"));
        }
    }
    Ok(())
}

/// The permissions of the item must hold the link that was made, read access for exactly `want`, and nothing else but the
/// owner. A missing recipient is `recipients`; an extra identity, another or broader link, an inherited one, a partial page
/// or a shape that cannot be read is `share-denied`.
fn readback(j: &Value, made: &Made, want: &BTreeSet<String>) -> FR<()> {
    if j.get("@odata.nextLink").is_some() {
        return Err(denied("partial"));
    }
    let all = j.get("value").and_then(Value::as_array).ok_or_else(|| denied("shape"))?;
    let mut ours: Option<&Value> = None;
    for p in all {
        let Some(link) = p.get("link").filter(|l| !l.is_null()) else {
            if !p.get("roles").is_some_and(|r| only(r, "owner")) {
                return Err(denied("permission"));
            }
            continue;
        };
        if link.get("scope").and_then(Value::as_str) != Some("users") {
            return Err(denied("scope"));
        }
        let same = link.get("webUrl").and_then(Value::as_str) == Some(made.url.as_str())
            && made.id.as_deref().is_none_or(|i| p.get("id").and_then(Value::as_str) == Some(i));
        if !same || ours.replace(p).is_some() {
            return Err(denied("link"));
        }
    }
    let p = ours.ok_or_else(|| denied("link"))?;
    if p.get("inheritedFrom").is_some_and(|v| !v.is_null()) {
        return Err(denied("inherited"));
    }
    if p["link"].get("type").and_then(Value::as_str) != Some("view") || !p.get("roles").is_some_and(|r| only(r, "read")) {
        return Err(denied("type"));
    }
    let identities = p.get("grantedToIdentitiesV2").and_then(Value::as_array).ok_or_else(|| denied("identities"))?;
    let mut got = BTreeSet::new();
    for i in identities {
        let entry = i.as_object().filter(|o| o.len() == 1).ok_or_else(|| denied("identity"))?;
        let id = entry.get("user").and_then(|u| u.get("id")).and_then(Value::as_str).and_then(guid).ok_or_else(|| denied("identity"))?;
        if !got.insert(id) {
            return Err(denied("duplicate"));
        }
    }
    if got.difference(want).next().is_some() {
        return Err(denied("extra"));
    }
    if want.difference(&got).next().is_some() {
        return Err(recipients("missing"));
    }
    Ok(())
}

/// A `users` view link to the item that holds read access for `recipients` and nobody else: the link is made, granted and
/// read back from the permissions of the item, and its URL is returned only when the readback shows that link and exactly
/// those people. Nothing is widened to make a send pass. A failure leaves the item to the caller's cleanup.
pub async fn link_for(http: &Http, token: &str, item: &Uploaded, recipients: &[String], deadline: Instant) -> FR<String> {
    let mut want = BTreeSet::new();
    for r in recipients {
        want.insert(guid(r).ok_or_else(|| self::recipients("member"))?);
    }
    if want.is_empty() || want.len() > MAX_RECIPIENTS {
        return Err(self::recipients("count"));
    }
    if item.drive_id.is_empty() || item.item_id.is_empty() {
        return Err(denied("item"));
    }
    let base = format!("{GRAPH}/drives/{}/items/{}", enc(&item.drive_id), enc(&item.item_id));
    let body = json!({ "type": "view", "scope": "users" });
    let link = made(&call(http, token, "share-link", "POST", &format!("{base}/createLink"), Some(&body), deadline).await?)?;
    let grant = json!({ "recipients": want.iter().map(|o| json!({ "objectId": o })).collect::<Vec<_>>(), "roles": ["read"] });
    let url = format!("{GRAPH}/shares/{}/permission/grant", share_id(&link.url));
    grant_ok(&call(http, token, "share-grant", "POST", &url, Some(&grant), deadline).await?)?;
    readback(&call(http, token, "share-permissions", "GET", &format!("{base}/permissions"), None, deadline).await?, &link, &want)?;
    Ok(link.url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::http::Request;
    use crate::agent::testing::{Net, run, temp_dir};
    use crate::agent::token::{StoredToken, Token};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const ME: &str = "11111111-1111-4111-8111-11111111111a";
    const ME_UP: &str = "11111111-1111-4111-8111-11111111111A";
    const ANNA: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const ANNA_UP: &str = "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA";
    const A: &str = "a0a0a0a0-0000-4000-8000-000000000001";
    const A_UP: &str = "A0A0A0A0-0000-4000-8000-000000000001";
    const B: &str = "a0a0a0a0-0000-4000-8000-000000000002";
    const B_UP: &str = "A0A0A0A0-0000-4000-8000-000000000002";
    const C: &str = "a0a0a0a0-0000-4000-8000-000000000003";
    const X: &str = "a0a0a0a0-0000-4000-8000-000000000004";
    const CHAT: &str = "19:chat@thread.v2";
    const TOKEN: &str = "tok-graph-test";
    const MARK: &str = "SECRETMARK7f3a";
    const LINK: &str = "https://contoso-my.sharepoint.example.test/:b:/g/personal/x/Eabc?e=SECRETMARK7f3a";
    const OTHER: &str = "https://contoso-my.sharepoint.example.test/:b:/g/personal/x/Eother?e=2";

    fn mri(g: &str) -> String {
        format!("8:orgid:{g}")
    }

    fn mris(g: &[&str]) -> Vec<String> {
        g.iter().map(|x| mri(x)).collect()
    }

    fn strings(g: &[&str]) -> Vec<String> {
        g.iter().map(|x| x.to_string()).collect()
    }

    fn reason<T: std::fmt::Debug>(r: FR<T>) -> (Reason, String) {
        let e = r.expect_err("a refusal");
        (e.reason, e.detail)
    }

    fn n(i: usize) -> String {
        format!("00000000-0000-4000-8000-{i:012x}")
    }

    #[test]
    fn recipients_of_leaves_oneself_out_dedupes_and_refuses_what_it_cannot_name() {
        let r = |chat: &str, m: &[String]| recipients_of(chat, m, ME);
        assert_eq!(r("48:notes", &mris(&[ME, A])), Ok(vec![]));
        assert_eq!(r("48:notes", &strings(&["8:live:x"])), Ok(vec![]));
        assert_eq!(r("48:notes", &[]), Ok(vec![]));
        assert_eq!(r(CHAT, &mris(&[ME_UP, ANNA])), Ok(vec![ANNA.to_string()]));
        assert_eq!(r(CHAT, &mris(&[ME, ANNA_UP])), Ok(vec![ANNA.to_string()]));
        assert_eq!(r(CHAT, &mris(&[ME, A, A_UP, B, A])), Ok(strings(&[A, B])));
        assert_eq!(r(CHAT, &mris(&[B, ME, A])), Ok(strings(&[A, B])));
        let upper_prefix = vec![format!("8:ORGID:{A}"), mri(ME)];
        assert_eq!(r(CHAT, &upper_prefix), Ok(strings(&[A])));
        for bad in [
            "8:live:x",
            "4:+391234567890",
            "8:orgid:",
            "8:orgid:not-a-guid",
            "8:orgid: ",
            "19:x@thread.v2",
            "",
            "8:orgid:{a0a0a0a0-0000-4000-8000-000000000001}",
        ] {
            let mut members = mris(&[ME, A]);
            members.push(bad.to_string());
            assert_eq!(reason(r(CHAT, &members)).0, Reason::Recipients, "{bad}");
        }
        assert_eq!(reason(r(CHAT, &[])).0, Reason::Recipients);
        assert_eq!(reason(r(CHAT, &mris(&[ME]))).0, Reason::Recipients);
        assert_eq!(reason(r(CHAT, &mris(&[ME, ME_UP]))).0, Reason::Recipients);
        assert_eq!(reason(recipients_of(CHAT, &mris(&[ME, A]), "me")).0, Reason::Recipients);
        assert_eq!(reason(recipients_of(CHAT, &mris(&[ME, A]), "")).0, Reason::Recipients);
        let with_me = |others: usize| -> Vec<String> { std::iter::once(mri(ME)).chain((0..others).map(|i| mri(&n(i)))).collect() };
        assert_eq!(r(CHAT, &with_me(50)).map(|v| v.len()), Ok(50));
        assert_eq!(reason(r(CHAT, &with_me(51))), (Reason::Recipients, "count".into()));
        assert_eq!(reason(r(CHAT, &with_me(0))), (Reason::Recipients, "count".into()));
    }

    #[test]
    fn a_member_list_without_the_sender_is_never_the_whole_chat() {
        let r = |m: &[String]| recipients_of(CHAT, m, ME);
        assert_eq!(r(&mris(&[ME, A, B])), Ok(strings(&[A, B])));
        assert_eq!(reason(r(&mris(&[A, B]))), (Reason::Recipients, "self".into()));
        assert_eq!(reason(r(&mris(&[A]))), (Reason::Recipients, "self".into()));
        let without_me: Vec<String> = (0..50).map(|i| mri(&n(i))).collect();
        assert_eq!(reason(r(&without_me)), (Reason::Recipients, "self".into()));
        let fifty_one: Vec<String> = (0..51).map(|i| mri(&n(i))).collect();
        assert_eq!(reason(r(&fifty_one)).0, Reason::Recipients);
        assert_eq!(recipients_of("48:notes", &mris(&[A, B]), ME), Ok(vec![]));
    }

    #[test]
    fn a_fresh_list_that_drops_the_sender_is_refused_with_or_without_a_matching_summary() {
        let net = Net::new();
        let api = api(&net);
        let answer = Rc::new(RefCell::new(json!({ "chats": [chat(&[ME, A, B])] })));
        csa(&net, &answer, 200);
        let stated = |members: &[&str], total: u64| {
            let mut c = chat(members);
            c["membershipSummary"] = json!({ "totalMemberCount": total });
            json!({ "chats": [c] })
        };
        let now = || run(current_recipients(&api, CHAT, ME));
        assert_eq!(now(), Ok(strings(&[A, B])));
        *answer.borrow_mut() = stated(&[ME, A, B], 3);
        assert_eq!(now(), Ok(strings(&[A, B])));
        *answer.borrow_mut() = json!({ "chats": [chat(&[A, B])] });
        assert_eq!(reason(now()), (Reason::Recipients, "self".into()));
        *answer.borrow_mut() = stated(&[A, B], 2);
        assert_eq!(reason(now()), (Reason::Recipients, "self".into()));
        *answer.borrow_mut() = stated(&[A, B], 3);
        assert_eq!(reason(now()), (Reason::Recipients, "partial".into()));
        *answer.borrow_mut() = json!({ "chats": [chat(&[ME, A, B])] });
        assert_eq!(now(), Ok(strings(&[A, B])));
    }

    fn api(net: &Net) -> Api {
        let file = temp_dir().join("light-token.json");
        StoredToken { refresh_token: "rt".into(), client_id: "c".into(), tenant_id: "t".into(), region: "emea".into(), expires_on: 0, capture_id: None }
            .save(&file)
            .expect("token");
        Api::new(Rc::new(Token::new(file, None, net.http())), net.http())
    }

    /// The token endpoint answers a token and the chat list answers what `chats` holds now, with `status`.
    fn csa(net: &Net, chats: &Rc<RefCell<Value>>, status: u16) {
        let chats = chats.clone();
        net.answer(move |s| {
            if s.url.contains("/oauth2/v2.0/token") || s.url.contains("/api/token-resource") {
                (200, r#"{"access_token":"t","token":"t"}"#.into())
            } else if s.url.contains("/api/csa/") {
                (status, chats.borrow().to_string())
            } else {
                (404, String::new())
            }
        });
    }

    fn chat(members: &[&str]) -> Value {
        json!({ "id": CHAT, "members": members.iter().map(|m| json!({ "mri": mri(m) })).collect::<Vec<_>>() })
    }

    fn lists(net: &Net) -> usize {
        net.requests().iter().filter(|s| s.url.contains("/api/csa/")).count()
    }

    #[test]
    fn members_are_read_again_at_send_time_not_taken_from_the_snapshot() {
        let net = Net::new();
        let api = api(&net);
        let answer = Rc::new(RefCell::new(json!({ "chats": [chat(&[ME, A, B])] })));
        csa(&net, &answer, 200);
        let snapshot = recipients_of(CHAT, &mris(&[ME, A, B]), ME);
        assert_eq!(snapshot, Ok(strings(&[A, B])));
        assert_eq!(run(current_recipients(&api, CHAT, ME)), Ok(strings(&[A, B])));
        *answer.borrow_mut() = json!({ "chats": [chat(&[ME, A, C])] });
        assert_eq!(run(current_recipients(&api, CHAT, ME)), Ok(strings(&[A, C])));
        assert_eq!(lists(&net), 2);
    }

    #[test]
    fn a_chat_that_is_missing_unreadable_or_not_whole_in_the_fresh_answer_gives_recipients() {
        let net = Net::new();
        let api = api(&net);
        let answer = Rc::new(RefCell::new(json!({ "chats": [] })));
        csa(&net, &answer, 200);
        let now = || reason(run(current_recipients(&api, CHAT, ME)));
        assert_eq!(now(), (Reason::Recipients, "chat".into()));
        *answer.borrow_mut() = json!({ "chats": [{ "id": "19:other@thread.v2", "members": [{ "mri": mri(A) }] }] });
        assert_eq!(now(), (Reason::Recipients, "chat".into()));
        *answer.borrow_mut() = json!({ "chats": [chat(&[ME, A]), chat(&[ME, B])] });
        assert_eq!(now(), (Reason::Recipients, "chat".into()));
        *answer.borrow_mut() = json!({ "chats": [{ "id": CHAT }] });
        assert_eq!(now(), (Reason::Recipients, "members".into()));
        *answer.borrow_mut() = json!({ "chats": [{ "id": CHAT, "members": [{ "mri": mri(A) }, { "displayName": "no mri" }] }] });
        assert_eq!(now(), (Reason::Recipients, "members".into()));
        let mut counted = chat(&[ME, A]);
        counted["membershipSummary"] = json!({ "totalMemberCount": 3 });
        *answer.borrow_mut() = json!({ "chats": [counted.clone()] });
        assert_eq!(now(), (Reason::Recipients, "partial".into()));
        counted["membershipSummary"] = json!({ "userCount": 2 });
        *answer.borrow_mut() = json!({ "chats": [counted.clone()] });
        assert_eq!(now(), (Reason::Recipients, "partial".into()));
        counted["membershipSummary"] = json!({ "totalMemberCount": 2 });
        *answer.borrow_mut() = json!({ "chats": [counted] });
        assert_eq!(run(current_recipients(&api, CHAT, ME)), Ok(strings(&[A])));
        *answer.borrow_mut() = json!({ "chats": [chat(&[ME, A])] });
        csa(&net, &answer, 500);
        assert_eq!(now(), (Reason::Recipients, "chat-list".into()));
        net.fail("connection refused");
        assert_eq!(now(), (Reason::Recipients, "chat-list".into()));
    }

    #[test]
    fn the_chat_with_oneself_has_no_recipient_and_reads_nothing() {
        let net = Net::new();
        let api = api(&net);
        assert_eq!(run(current_recipients(&api, "48:notes", ME)), Ok(vec![]));
        assert!(net.requests().is_empty());
    }

    #[test]
    fn share_id_is_u_bang_and_url_safe_base64_without_padding() {
        let id = share_id("https://x/y?a=b>");
        assert!(id.starts_with("u!") && !id.contains(['=', '+', '/']), "{id}");
        assert_eq!(share_id("https://x/y?a=b>"), "u!aHR0cHM6Ly94L3k_YT1iPg");
        assert_eq!(share_id("a"), "u!YQ");
    }

    fn item() -> Uploaded {
        Uploaded {
            drive_id: "D".into(),
            item_id: "I".into(),
            name: "a.pdf".into(),
            web_url: "https://files.example.test/a".into(),
            web_dav_url: None,
            etag_guid: "AAAA".into(),
            size: 10,
        }
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn user(id: &str) -> Value {
        json!({ "user": { "id": id, "displayName": "Synthetic" } })
    }

    fn created(scope: &str, kind: &str) -> Value {
        json!({ "id": "PERM-1", "roles": ["read"], "link": { "type": kind, "scope": scope, "webUrl": LINK } })
    }

    fn ours(ids: &[&str]) -> Value {
        let mut p = created("users", "view");
        p["grantedToIdentitiesV2"] = json!(ids.iter().map(|i| user(i)).collect::<Vec<_>>());
        p
    }

    fn owner() -> Value {
        json!({ "id": "OWNER", "roles": ["owner"], "grantedToV2": { "siteUser": { "id": "1" } } })
    }

    fn foreign(scope: &str, url: &str) -> Value {
        json!({ "id": "P2", "roles": ["read"], "link": { "type": "view", "scope": scope, "webUrl": url } })
    }

    fn page(v: Vec<Value>) -> String {
        json!({ "value": v }).to_string()
    }

    /// The Graph of a test: the answers (status, body) of `createLink`, the grant and the permissions read.
    fn graph(net: &Net, create: (u16, String), grant: (u16, String), read: (u16, String)) {
        net.answer(move |s| {
            if s.method == "POST" && s.url.ends_with("/createLink") {
                create.clone()
            } else if s.method == "POST" && s.url.contains("/permission/grant") {
                grant.clone()
            } else if s.method == "GET" && s.url.ends_with("/permissions") {
                read.clone()
            } else {
                (599, "unexpected".into())
            }
        });
    }

    /// Graph as it should answer for a link made for `ids`, the owner and that link read back.
    fn good(net: &Net, ids: &[&str]) {
        graph(net, (200, created("users", "view").to_string()), (200, page(vec![ours(ids)])), (200, page(vec![owner(), ours(ids)])));
    }

    fn read_with(net: &Net, perms: Vec<Value>) {
        graph(net, (200, created("users", "view").to_string()), (200, page(vec![ours(&[A, B])])), (200, page(perms)));
    }

    fn link_in(http: &Http, rec: &[&str], deadline: Instant) -> FR<String> {
        run(link_for(http, TOKEN, &item(), &strings(rec), deadline))
    }

    fn link(net: &Net, rec: &[&str]) -> FR<String> {
        link_in(&net.http(), rec, far())
    }

    fn paths(net: &Net) -> Vec<String> {
        net.requests().iter().map(|s| format!("{} {}", s.method, s.url.strip_prefix(GRAPH).unwrap_or(&s.url))).collect()
    }

    fn assert_no_leak(e: &FileFail) {
        let all = format!("{e:?} {}", e.reason.sentence());
        for bad in [MARK, "sharepoint", "graph.microsoft", "u!", "Bearer", TOKEN, "http"] {
            assert!(!all.contains(bad), "{bad} in {all}");
        }
    }

    #[test]
    fn link_for_asks_for_a_view_link_of_scope_users_grants_the_recipients_and_reads_them_back() {
        let net = Net::new();
        good(&net, &[A, B]);
        let labels: Rc<RefCell<Vec<Option<&'static str>>>> = Rc::default();
        let (inner, seen) = (net.http(), labels.clone());
        let http: Http = Rc::new(move |r: Request| {
            seen.borrow_mut().push(r.label);
            inner(r)
        });
        assert_eq!(link_in(&http, &[B, A], far()), Ok(LINK.to_string()));
        let reqs = net.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!((reqs[0].method.as_str(), reqs[0].url.as_str()), ("POST", "https://graph.microsoft.com/v1.0/drives/D/items/I/createLink"));
        assert_eq!(reqs[0].text(), r#"{"type":"view","scope":"users"}"#);
        let grant_url = format!("https://graph.microsoft.com/v1.0/shares/{}/permission/grant", share_id(LINK));
        assert_eq!((reqs[1].method.as_str(), reqs[1].url.as_str()), ("POST", grant_url.as_str()));
        assert!(share_id(LINK).starts_with("u!") && !share_id(LINK).contains(['=', '+', '/']));
        assert_eq!(reqs[1].json(), json!({ "recipients": [{ "objectId": A }, { "objectId": B }], "roles": ["read"] }));
        assert_eq!((reqs[2].method.as_str(), reqs[2].url.as_str()), ("GET", "https://graph.microsoft.com/v1.0/drives/D/items/I/permissions"));
        for s in &reqs {
            assert_eq!(s.header("Authorization"), Some("Bearer tok-graph-test"));
        }
        assert_eq!(*labels.borrow(), [Some("share-link"), Some("share-grant"), Some("share-permissions")]);
    }

    #[test]
    fn the_readback_matches_identities_of_any_case_in_any_order_next_to_the_owner() {
        let net = Net::new();
        let mut p = ours(&[B_UP, A]);
        p["inheritedFrom"] = Value::Null;
        graph(&net, (201, created("users", "view").to_string()), (200, page(vec![ours(&[A, B])])), (200, page(vec![p, owner()])));
        assert_eq!(link(&net, &[A, A_UP, B]), Ok(LINK.to_string()));
        assert_eq!(paths(&net).len(), 3);
    }

    #[test]
    fn a_link_of_another_scope_is_never_used() {
        for (scope, kind) in [("anonymous", "view"), ("organization", "view"), ("users", "edit"), ("", "view")] {
            let net = Net::new();
            graph(&net, (200, created(scope, kind).to_string()), (200, page(vec![ours(&[A])])), (200, page(vec![ours(&[A])])));
            let e = link(&net, &[A]).expect_err("refused");
            assert_eq!(e.reason, Reason::ShareDenied, "{scope} {kind}");
            assert_eq!(paths(&net), ["POST /drives/D/items/I/createLink"], "{scope} {kind}");
            assert_no_leak(&e);
        }
        for bad in [
            json!({ "value": [foreign("anonymous", LINK)] }),
            json!({ "value": [ours(&[A]), foreign("organization", OTHER)] }),
            json!({ "value": [foreign("users", LINK), { "link": { "scope": "anonymous" } }] }),
            json!({ "link": { "scope": "organization", "webUrl": LINK }, "value": [] }),
            json!({ "value": "x" }),
            json!([]),
        ] {
            let net = Net::new();
            graph(&net, (200, created("users", "view").to_string()), (200, bad.to_string()), (200, page(vec![ours(&[A])])));
            let e = link(&net, &[A]).expect_err("refused");
            assert_eq!(e.reason, Reason::ShareDenied, "{bad}");
            assert_eq!(paths(&net).len(), 2, "no readback after {bad}");
            assert_no_leak(&e);
        }
    }

    #[test]
    fn a_created_link_that_cannot_be_used_is_refused() {
        for body in [
            "not json".to_string(),
            "{}".to_string(),
            json!({ "link": { "scope": "users", "type": "view" } }).to_string(),
            json!({ "link": { "scope": "users", "type": "view", "webUrl": "http://insecure.example.test/x" } }).to_string(),
            json!({ "link": { "scope": "users", "type": "view", "webUrl": "https://user:pw@files.example.test/x" } }).to_string(),
            json!({ "link": { "scope": "users", "type": "view", "webUrl": "not a url" } }).to_string(),
            json!({ "roles": ["write"], "link": { "scope": "users", "type": "view", "webUrl": LINK } }).to_string(),
        ] {
            let net = Net::new();
            graph(&net, (200, body.clone()), (200, page(vec![])), (200, page(vec![])));
            let e = link(&net, &[A]).expect_err("refused");
            assert_eq!(e.reason, Reason::ShareDenied, "{body}");
            assert_eq!(paths(&net).len(), 1);
            assert_no_leak(&e);
        }
    }

    #[test]
    fn the_readback_refuses_a_missing_an_extra_or_a_broad_permission() {
        let mut inherited = ours(&[A, B]);
        inherited["inheritedFrom"] = json!({ "driveId": "D", "id": "FOLDER" });
        let mut other_id = ours(&[A, B]);
        other_id["id"] = json!("PERM-OTHER");
        let mut edit = ours(&[A, B]);
        edit["roles"] = json!(["write"]);
        let mut no_roles = ours(&[A, B]);
        no_roles.as_object_mut().expect("object").remove("roles");
        let mut edit_type = ours(&[A, B]);
        edit_type["link"]["type"] = json!("edit");
        let mut no_list = ours(&[A, B]);
        no_list.as_object_mut().expect("object").remove("grantedToIdentitiesV2");
        let mut not_list = ours(&[A, B]);
        not_list["grantedToIdentitiesV2"] = json!("A,B");
        let mut bare = ours(&[A, B]);
        bare["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "user": { "id": B } }, { "user": { "displayName": "no id" } }]);
        let mut email = ours(&[A, B]);
        email["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "email": { "address": "b@example.test" } }]);
        let mut group = ours(&[A, B]);
        group["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "user": { "id": B } }, { "group": { "id": X } }]);
        let mut mixed = ours(&[A, B]);
        mixed["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "user": { "id": B }, "group": { "id": X } }]);
        let mut not_guid = ours(&[A, B]);
        not_guid["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "user": { "id": "bob@example.test" } }]);
        let mut twice = ours(&[A, B]);
        twice["grantedToIdentitiesV2"] = json!([{ "user": { "id": A } }, { "user": { "id": B } }, { "user": { "id": B.to_uppercase() } }]);
        let cases: Vec<(&str, Vec<Value>, Reason)> = vec![
            ("one recipient absent", vec![owner(), ours(&[A])], Reason::Recipients),
            ("no identity at all", vec![owner(), ours(&[])], Reason::Recipients),
            ("an extra user", vec![owner(), ours(&[A, B, X])], Reason::ShareDenied),
            ("an extra user and a missing one", vec![owner(), ours(&[A, X])], Reason::ShareDenied),
            ("another user instead", vec![owner(), ours(&[X, C])], Reason::ShareDenied),
            ("a duplicate identity", vec![owner(), twice], Reason::ShareDenied),
            ("an anonymous link", vec![owner(), ours(&[A, B]), foreign("anonymous", OTHER)], Reason::ShareDenied),
            ("an organization link", vec![owner(), ours(&[A, B]), foreign("organization", OTHER)], Reason::ShareDenied),
            ("an organization link of the same URL", vec![owner(), foreign("organization", LINK), ours(&[A, B])], Reason::ShareDenied),
            (
                "an inherited anonymous link",
                vec![owner(), ours(&[A, B]), {
                    let mut p = foreign("anonymous", OTHER);
                    p["inheritedFrom"] = json!({ "id": "FOLDER" });
                    p
                }],
                Reason::ShareDenied,
            ),
            (
                "an inherited organization link",
                vec![owner(), ours(&[A, B]), {
                    let mut p = foreign("organization", OTHER);
                    p["inheritedFrom"] = json!({ "id": "FOLDER" });
                    p
                }],
                Reason::ShareDenied,
            ),
            (
                "a link without a scope",
                vec![owner(), ours(&[A, B]), json!({ "id": "P3", "roles": ["read"], "link": { "type": "view", "webUrl": OTHER } })],
                Reason::ShareDenied,
            ),
            ("another users link", vec![owner(), ours(&[A, B]), foreign("users", OTHER)], Reason::ShareDenied),
            ("only another users link", vec![owner(), foreign("users", OTHER)], Reason::ShareDenied),
            ("the link made is absent", vec![owner()], Reason::ShareDenied),
            ("the link made under another permission id", vec![owner(), other_id], Reason::ShareDenied),
            ("the link made twice", vec![owner(), ours(&[A, B]), ours(&[A, B])], Reason::ShareDenied),
            ("the link made inherited", vec![owner(), inherited], Reason::ShareDenied),
            ("a write role", vec![owner(), edit], Reason::ShareDenied),
            ("no role", vec![owner(), no_roles], Reason::ShareDenied),
            ("a link type of edit", vec![owner(), edit_type], Reason::ShareDenied),
            (
                "a direct read grant to someone",
                vec![owner(), ours(&[A, B]), json!({ "id": "P4", "roles": ["read"], "grantedToV2": { "user": { "id": X } } })],
                Reason::ShareDenied,
            ),
            ("a direct permission without roles", vec![owner(), ours(&[A, B]), json!({ "id": "P5" })], Reason::ShareDenied),
            ("no identity list", vec![owner(), no_list], Reason::ShareDenied),
            ("an identity list that is not a list", vec![owner(), not_list], Reason::ShareDenied),
            ("an identity without an id", vec![owner(), bare], Reason::ShareDenied),
            ("an email only identity", vec![owner(), email], Reason::ShareDenied),
            ("a group identity", vec![owner(), group], Reason::ShareDenied),
            ("an identity of two kinds", vec![owner(), mixed], Reason::ShareDenied),
            ("an id that is not a guid", vec![owner(), not_guid], Reason::ShareDenied),
        ];
        for (name, perms, want) in cases {
            let net = Net::new();
            read_with(&net, perms);
            let e = link(&net, &[A, B]).expect_err(name);
            assert_eq!(e.reason, want, "{name}: {}", e.detail);
            assert_eq!(paths(&net).len(), 3, "{name}");
            assert_no_leak(&e);
        }
    }

    #[test]
    fn a_permissions_answer_that_cannot_be_read_or_is_only_a_page_is_share_denied() {
        let full = json!({ "value": [owner(), ours(&[A, B])], "@odata.nextLink": "https://graph.microsoft.com/v1.0/drives/D/items/I/permissions?$skiptoken=SECRETMARK7f3a" });
        for body in [
            "not json".to_string(),
            "".to_string(),
            "[]".to_string(),
            "{}".to_string(),
            json!({ "value": "x" }).to_string(),
            json!({ "value": null }).to_string(),
            full.to_string(),
            json!({ "value": [], "@odata.nextLink": "x" }).to_string(),
        ] {
            let net = Net::new();
            graph(&net, (200, created("users", "view").to_string()), (200, page(vec![ours(&[A, B])])), (200, body.clone()));
            let e = link(&net, &[A, B]).expect_err("refused");
            assert_eq!(e.reason, Reason::ShareDenied, "{body}");
            assert_no_leak(&e);
        }
    }

    #[test]
    fn recipients_that_cannot_be_granted_are_refused_before_any_request() {
        let fifty_one: Vec<String> = (0..51).map(n).collect();
        let cases: Vec<Vec<String>> = vec![vec![], strings(&["not-a-guid"]), strings(&[A, "8:orgid:x"]), vec![mri(A)], fifty_one];
        for rec in cases {
            let net = Net::new();
            good(&net, &[A]);
            assert_eq!(reason(run(link_for(&net.http(), TOKEN, &item(), &rec, far()))).0, Reason::Recipients);
            assert!(net.requests().is_empty());
        }
        let net = Net::new();
        let fifty: Vec<String> = (0..50).map(n).collect();
        let ids: Vec<&str> = fifty.iter().map(String::as_str).collect();
        graph(&net, (200, created("users", "view").to_string()), (200, page(vec![ours(&ids)])), (200, page(vec![owner(), ours(&ids)])));
        assert_eq!(run(link_for(&net.http(), TOKEN, &item(), &fifty, far())), Ok(LINK.to_string()));
        for bad in [Uploaded { drive_id: String::new(), ..item() }, Uploaded { item_id: String::new(), ..item() }] {
            let net = Net::new();
            good(&net, &[A]);
            assert_eq!(reason(run(link_for(&net.http(), TOKEN, &bad, &strings(&[A]), far()))).0, Reason::ShareDenied);
            assert!(net.requests().is_empty());
        }
    }

    #[test]
    fn item_ids_are_encoded_in_the_path() {
        let net = Net::new();
        good(&net, &[A]);
        let odd = Uploaded { drive_id: "b!Ab-c_d".into(), item_id: "01/A B?x".into(), ..item() };
        run(link_for(&net.http(), TOKEN, &odd, &strings(&[A]), far())).expect("link");
        assert_eq!(paths(&net)[0], "POST /drives/b!Ab-c_d/items/01%2FA%20B%3Fx/createLink");
    }

    #[test]
    fn sharing_failed_and_403_are_share_denied() {
        let sharing_failed = r#"{"error":{"code":"sharingFailed","message":"https://contoso.example.test/SECRETMARK7f3a"}}"#;
        let ok_create = created("users", "view").to_string();
        for (status, body) in [(403, sharing_failed), (403, "{}"), (400, sharing_failed), (404, ""), (429, ""), (500, ""), (503, sharing_failed)] {
            for stage in 0..3 {
                let net = Net::new();
                let failed = (status, body.to_string());
                let step = |at: usize, ok: String| if stage == at { failed.clone() } else { (200, ok) };
                graph(&net, step(0, ok_create.clone()), step(1, page(vec![ours(&[A])])), step(2, page(vec![owner(), ours(&[A])])));
                let e = link(&net, &[A]).expect_err("refused");
                let detail = format!("status {status}");
                assert_eq!((e.reason, e.detail.as_str()), (Reason::ShareDenied, detail.as_str()), "stage {stage}");
                assert_eq!(paths(&net).len(), stage + 1, "no request after the failed one");
                assert_no_leak(&e);
            }
        }
    }

    fn no_answer(text: String) -> futures_util::future::LocalBoxFuture<'static, Result<crate::agent::http::Response, String>> {
        Box::pin(async move { Err(text) })
    }

    #[test]
    fn a_network_error_is_share_denied_with_a_fixed_word() {
        for stage in 0..3 {
            let net = Net::new();
            good(&net, &[A]);
            let (inner, count) = (net.http(), Rc::new(RefCell::new(0)));
            let http: Http = Rc::new(move |r: Request| {
                let i = *count.borrow();
                *count.borrow_mut() += 1;
                if i == stage { no_answer(format!("error sending request for url ({LINK})")) } else { inner(r) }
            });
            let e = link_in(&http, &[A], far()).expect_err("refused");
            assert_eq!((e.reason, e.detail.as_str()), (Reason::ShareDenied, "network"), "stage {stage}");
            assert_no_leak(&e);
        }
    }

    fn stall() -> futures_util::future::LocalBoxFuture<'static, Result<crate::agent::http::Response, String>> {
        Box::pin(std::future::pending())
    }

    #[test]
    fn a_hung_answer_past_the_deadline_ends_with_share_denied() {
        for (hang, requests) in [("/createLink", 0), ("/permission/grant", 1), ("/permissions", 2)] {
            let net = Net::new();
            good(&net, &[A, B]);
            let inner = net.http();
            let entered = Rc::new(Cell::new(0));
            let seen = entered.clone();
            let http: Http = Rc::new(move |r: Request| {
                if r.url.contains(hang) {
                    seen.set(seen.get() + 1);
                    stall()
                } else {
                    inner(r)
                }
            });
            // the clock of the deadline starts inside the runtime, so building it never eats the 150 ms
            let (out, took) = run(async {
                let started = Instant::now();
                let out = link_for(&http, TOKEN, &item(), &strings(&[A, B]), started + Duration::from_millis(150)).await;
                (out, started.elapsed())
            });
            let e = out.expect_err("refused");
            assert!(took < Duration::from_secs(5), "{hang}");
            assert_eq!((e.reason, e.detail.as_str()), (Reason::ShareDenied, "deadline"), "{hang}");
            assert_eq!(entered.get(), 1, "{hang}: the request that never answers was made once");
            assert_eq!(net.requests().len(), requests, "{hang}: nothing before it but the steps already done, nothing after");
            assert_no_leak(&e);
        }
    }

    #[test]
    fn a_deadline_already_gone_sends_nothing() {
        let net = Net::new();
        good(&net, &[A]);
        let gone = Instant::now().checked_sub(Duration::from_millis(1)).unwrap_or_else(Instant::now);
        let e = link_in(&net.http(), &[A], gone).expect_err("refused");
        assert_eq!((e.reason, e.detail.as_str()), (Reason::ShareDenied, "deadline"));
        assert!(net.requests().is_empty());
    }
}
