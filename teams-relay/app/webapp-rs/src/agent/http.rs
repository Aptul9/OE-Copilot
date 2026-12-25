//! The requests of a light slot: its own connections, as each account had in a process of its own (src/agent/light/
//! connections.ts), behind the function of push/http.rs the tests replace; the slow ones logged
//! (src/agent/light/slow-requests.ts).

use super::{Fail, R, warn};
pub use crate::push::http::{Http, Request, Response};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Requests that took this long are logged, with when their answer started.
const SLOW_MS: u128 = 10_000;

/// A client of its own for one slot: no redirects, rustls with the webpki roots (on Windows its certificate store too).
pub fn slot_http() -> Http {
    slow_after(SLOW_MS)
}

/// `slot_http`, logging the requests that took `slow_ms` or more.
fn slow_after(slow_ms: u128) -> Http {
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(10)).build().expect("HTTP client");
    Rc::new(move |r: Request| {
        let client = client.clone();
        Box::pin(async move {
            let started = Instant::now();
            let hidden = thread_read(r.method, &r.url);
            let what = describe(&r);
            let what = match &hidden {
                Some(id) => without_id(&what, id),
                None => what,
            };
            let label = r.label;
            let method = reqwest::Method::from_bytes(r.method.as_bytes()).map_err(|e| e.to_string())?;
            // a POST or PUT without a body says so, as fetch does: Teams' authz answers 411 to one without a length
            let empty = r.body.is_empty() && (method == reqwest::Method::POST || method == reqwest::Method::PUT);
            let mut b = client.request(method, &r.url).timeout(r.timeout);
            for (k, v) in &r.headers {
                if !k.eq_ignore_ascii_case("content-length") {
                    b = b.header(k.as_str(), v.as_str());
                }
            }
            if empty {
                b = b.header(reqwest::header::CONTENT_LENGTH, "0");
            }
            let failed = |e: reqwest::Error| {
                let text = failure(&e, label);
                match &hidden {
                    Some(id) => without_id(&text, id),
                    None => text,
                }
            };
            let slow = |answer: Option<u128>, status: Option<u16>, error: Option<&str>| {
                if let Some(line) = slow_line(&what, started.elapsed().as_millis(), slow_ms, answer, status, error) {
                    warn("fetch", &line, &[]);
                }
            };
            let res = match b.body(r.body).send().await {
                Ok(res) => res,
                Err(e) => {
                    let e = failed(e);
                    slow(None, None, Some(&e));
                    return Err(e);
                }
            };
            let answer = started.elapsed().as_millis();
            let status = res.status().as_u16();
            let headers = res.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
            let body = match res.bytes().await {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    let e = failed(e);
                    slow(Some(answer), Some(status), Some(&e));
                    return Err(e);
                }
            };
            slow(Some(answer), Some(status), None);
            Ok(Response { status, headers, body })
        })
    })
}

/// What a log names of a request: its method and its origin and path, or the fixed label of a request whose URL is a
/// secret or holds the name of a file.
fn describe(r: &Request) -> String {
    match r.label {
        Some(label) => format!("{} {label}", r.method),
        None => format!("{} {}", r.method, origin_and_path(&r.url)),
    }
}

/// The thread of a meeting chat read on its own (`chatsvc::thread_properties`), `GET .../conversations/<id>?view=msnp24Equivalent`:
/// the id as the URL holds it. No other request has that shape, and the id of this one is kept out of every line it can log.
fn thread_read(method: &str, url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok().filter(|u| method == "GET" && u.query() == Some("view=msnp24Equivalent"))?;
    let mut parts = u.path_segments()?.rev();
    let (id, parent) = (parts.next()?, parts.next()?);
    (parent == "conversations" && !id.is_empty()).then(|| id.to_string())
}

/// `text` without the id of a thread read, as the URL holds it and decoded.
fn without_id(text: &str, id: &str) -> String {
    let text = text.replace(id, "<thread>");
    match crate::js::decode_uri_component(id) {
        Some(plain) if !plain.is_empty() => text.replace(&plain, "<thread>"),
        _ => text,
    }
}

/// The origin and path of a URL, a Graph sharing link (`u!` and its encoded URL) cut to its marker.
fn origin_and_path(url: &str) -> String {
    let (origin, path) = match url::Url::parse(url) {
        Ok(u) => (u.origin().ascii_serialization(), u.path().to_string()),
        Err(_) => (String::new(), url.split('?').next().unwrap_or("").to_string()),
    };
    let path: Vec<&str> = path.split('/').map(|s| if s.starts_with("u!") { "u!" } else { s }).collect();
    format!("{origin}{}", path.join("/"))
}

/// Why a request got no answer: a fixed word when its URL is not for the log, the error and its causes otherwise.
fn failure(e: &reqwest::Error, label: Option<&str>) -> String {
    match (e.is_timeout(), label) {
        (true, _) => "The operation was aborted due to timeout".to_string(),
        (false, Some(_)) => if e.is_connect() { "connection failed" } else { "request failed" }.to_string(),
        (false, None) => chain(e),
    }
}

/// The log line of a request that took `slow_ms` or more.
fn slow_line(what: &str, took: u128, slow_ms: u128, answer: Option<u128>, status: Option<u16>, error: Option<&str>) -> Option<String> {
    if took < slow_ms {
        return None;
    }
    let answer = answer.map_or("none".to_string(), |a| format!("{a}ms"));
    let status = status.map(|s| format!(" status={s}")).unwrap_or_default();
    let error = error.map(|e| format!(" error={}", super::error_text(e))).unwrap_or_default();
    Some(format!("slow {what} after {took} ms answer={answer}{status}{error}"))
}

/// The error and its causes on one line.
fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        text = format!("{text}: {s}");
        source = s.source();
    }
    text
}

/// One request; a request that got no answer is a failure with the text of why.
pub async fn send(http: &Http, method: &'static str, url: &str, headers: Vec<(&str, String)>, body: Vec<u8>, timeout_ms: u64) -> R<Response> {
    send_as(http, None, method, url, headers, body, timeout_ms).await
}

/// `send` for a URL that is a secret or holds a file name: logs and failures carry `label`, never the URL.
pub async fn send_labeled(
    http: &Http,
    label: &'static str,
    method: &'static str,
    url: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
    timeout_ms: u64,
) -> R<Response> {
    send_as(http, Some(label), method, url, headers, body, timeout_ms).await
}

async fn send_as(
    http: &Http,
    label: Option<&'static str>,
    method: &'static str,
    url: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
    timeout_ms: u64,
) -> R<Response> {
    let headers = headers.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    http(Request { method, url: url.to_string(), headers, body, timeout: Duration::from_millis(timeout_ms), label }).await.map_err(Fail::Other)
}

/// The JSON of an answer, as `await r.json()`: a body that is not JSON is a failure.
pub fn json(r: &Response) -> R<serde_json::Value> {
    serde_json::from_slice(&r.body).map_err(|e| Fail::Other(format!("Unexpected token in JSON: {e}")))
}

/// `await r.json().catch(() => ({}))`
pub fn json_or_empty(r: &Response) -> serde_json::Value {
    serde_json::from_slice(&r.body).unwrap_or_else(|_| serde_json::json!({}))
}

pub fn text(r: &Response) -> String {
    String::from_utf8_lossy(&r.body).to_string()
}

/// Every value of a header the answer carries more than once (Set-Cookie).
pub fn all<'a>(r: &'a Response, name: &str) -> Vec<&'a str> {
    r.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The head of the request a local server received, the server answering 200.
    async fn sent(method: &'static str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("http://{}/api/authsvc/v1.0/authz", listener.local_addr().expect("addr"));
        let server = tokio::task::spawn_local(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.expect("read");
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await.expect("write");
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        let r = send(&slot_http(), method, &url, vec![("Authorization", "Bearer t".into())], body, 5_000).await.expect("answer");
        assert_eq!(r.status, 200);
        server.await.expect("server")
    }

    const ID: &str = "19:meeting_NEEDLEid@thread.v2";

    fn thread_url(base: &str) -> String {
        format!("{base}/api/chatsvc/emea/v1/users/ME/conversations/{}?view=msnp24Equivalent", crate::js::encode_uri_component(ID))
    }

    /// A server on a local port that answers its one connection with `reply` and closes it, or keeps it silent when `hold`.
    async fn serving(reply: &'static [u8], hold: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::task::spawn_local(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).await;
            if hold {
                tokio::time::sleep(Duration::from_secs(5)).await;
            } else {
                let _ = s.write_all(reply).await;
            }
        });
        base
    }

    /// What one request, with every request counted as slow, got and logged.
    async fn logged(url: &str, timeout_ms: u64) -> (R<Response>, Vec<String>) {
        crate::push::notify::tap();
        let got = send(&slow_after(0), "GET", url, vec![], vec![], timeout_ms).await;
        (got, crate::push::notify::tapped())
    }

    #[test]
    fn the_thread_read_of_a_meeting_chat_logs_no_thread_id_on_any_line_it_can_write() {
        crate::agent::testing::run(async {
            let whole: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
            let cut: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n{}";
            let cases = [
                ("answered", serving(whole, false).await, 5_000, false),
                ("cut off in its body", serving(cut, false).await, 5_000, true),
                ("timed out", serving(b"", true).await, 300, true),
                ("refused", "http://127.0.0.1:1".to_string(), 5_000, true),
            ];
            for (label, base, timeout_ms, fails) in cases {
                let (got, lines) = logged(&thread_url(&base), timeout_ms).await;
                assert_eq!(got.is_err(), fails, "{label}");
                assert!(lines.iter().any(|l| l.contains("slow GET ")), "{label}: the slow warn was written: {lines:?}");
                assert_eq!(lines.iter().any(|l| l.contains(" error=")), fails, "{label}: {lines:?}");
                assert!(lines.iter().all(|l| !l.contains("NEEDLEid")), "{label}: a line names the thread: {lines:?}");
                let text = got.err().map(|e| crate::agent::text_of(&e)).unwrap_or_default();
                assert!(!text.contains("NEEDLEid"), "{label}: the error text names the thread: {text}");
            }
            // every other request logs what it logged before: the path with the id, and the url in the text of its error
            let (_, lines) = logged(&format!("http://127.0.0.1:1/api/chatsvc/emea/v1/users/ME/conversations/{ID}/messages?view=msnp24Equivalent&pageSize=50"), 5_000).await;
            assert!(lines.iter().any(|l| l.contains("slow GET http://127.0.0.1:1/api/chatsvc/emea/v1/users/ME/conversations/19:meeting_NEEDLEid@thread.v2/messages")), "{lines:?}");
            assert!(lines.iter().any(|l| l.contains(" error=") && l.contains("NEEDLEid")), "the url stays in the text of its error: {lines:?}");
        });
    }

    #[test]
    fn only_the_read_of_one_thread_is_the_thread_read() {
        let url = |tail: &str| format!("https://teams.example/api/chatsvc/emea/v1/users/ME/conversations{tail}");
        let id = crate::js::encode_uri_component(ID);
        assert_eq!(thread_read("GET", &url(&format!("/{id}?view=msnp24Equivalent"))), Some(id.clone()));
        for (method, other) in [
            ("POST", format!("/{id}?view=msnp24Equivalent")),
            ("GET", format!("/{id}?view=msnp24Equivalent&pageSize=1")),
            ("GET", format!("/{id}")),
            ("GET", format!("/{id}/messages?view=msnp24Equivalent")),
            ("GET", format!("/{id}/properties?view=msnp24Equivalent")),
            ("GET", "?view=msnp24Equivalent".to_string()),
            ("GET", "/?view=msnp24Equivalent".to_string()),
        ] {
            assert_eq!(thread_read(method, &url(&other)), None, "{method} {other}");
        }
        assert_eq!(thread_read("GET", "not a url"), None);
        assert_eq!(without_id(&format!("a {id} b {ID} c"), &id), "a <thread> b <thread> c");
    }

    const MARK: &str = "SECRETMARK7f3a";

    fn marked(url: String, label: Option<&'static str>) -> Request {
        Request { method: "PUT", url, headers: vec![], body: b"data".to_vec(), timeout: Duration::from_secs(5), label }
    }

    /// The failure of a request to a local server that closes the connection, or the body of its answer, half way.
    async fn failing(label: Option<&'static str>, cut_body: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("http://{}/{MARK}/path?sig={MARK}", listener.local_addr().expect("addr"));
        tokio::task::spawn_local(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).await.expect("read");
            if cut_body {
                s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\nx").await.expect("write");
            }
        });
        slot_http()(marked(url, label)).await.expect_err("no answer")
    }

    #[test]
    fn a_labeled_request_is_named_by_its_label_and_a_sharing_link_is_cut() {
        let upload = marked(format!("https://upload.example.test/{MARK}/p?sig={MARK}"), Some("upload-range"));
        assert_eq!(describe(&upload), "PUT upload-range");
        let share = marked(format!("https://graph.example.test/v1.0/shares/u!{MARK}/permission/grant?x={MARK}"), None);
        assert_eq!(describe(&share), "PUT https://graph.example.test/v1.0/shares/u!/permission/grant");
    }

    #[test]
    fn the_slow_line_keeps_method_status_and_duration_and_nothing_of_the_url() {
        let what = describe(&marked(format!("https://upload.example.test/{MARK}?sig={MARK}"), Some("upload-range")));
        assert_eq!(slow_line(&what, 9_999, SLOW_MS, Some(10), Some(200), None), None);
        assert_eq!(slow_line(&what, 12_345, SLOW_MS, Some(11_000), Some(202), None).as_deref(), Some("slow PUT upload-range after 12345 ms answer=11000ms status=202"));
        assert_eq!(
            slow_line(&what, 12_345, SLOW_MS, None, None, Some("request failed")).as_deref(),
            Some("slow PUT upload-range after 12345 ms answer=none error=request failed")
        );
    }

    #[test]
    fn a_labeled_request_fails_with_a_fixed_text_for_a_reset_and_for_a_body_cut_short() {
        crate::agent::testing::run(async {
            for cut_body in [false, true] {
                let e = failing(Some("upload-range"), cut_body).await;
                assert_eq!(e, "request failed", "cut_body={cut_body}");
                let line = slow_line("PUT upload-range", 20_000, SLOW_MS, None, None, Some(&e)).expect("slow");
                assert!(!line.contains(MARK) && !line.contains("127.0.0.1") && !line.contains("sig="), "{line}");
            }
        });
    }

    #[test]
    fn a_post_or_put_without_a_body_carries_a_length_of_zero_as_fetch_does() {
        crate::agent::testing::run(async {
            assert!(sent("POST", vec![]).await.contains("\r\ncontent-length: 0\r\n"));
            assert!(sent("PUT", vec![]).await.contains("\r\ncontent-length: 0\r\n"));
            assert!(sent("POST", b"{}".to_vec()).await.contains("\r\ncontent-length: 2\r\n"));
            assert!(!sent("GET", vec![]).await.contains("content-length"));
        });
    }
}
