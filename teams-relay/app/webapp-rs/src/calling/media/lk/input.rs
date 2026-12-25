//! What reaches libwebrtc is checked here first, by functions that return a fixed label and never panic: the native
//! parser panics or refuses some inputs, and a refusal can leave a peer that never connected unusable. The labels are
//! safe to log, they never repeat the text they refused.

use super::super::IceServer;
use crate::calling::sdp;

/// The longest SDP text taken in.
const MAX_SDP: usize = 64 * 1024;
/// The codecs this client speaks, as an offer names them.
const CODECS: [&str; 4] = ["opus", "G722", "PCMU", "PCMA"];

type Check = Result<(), &'static str>;

fn plain(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// An SDP text of a size and character set libwebrtc is given.
pub(super) fn text(sdp: &str) -> Check {
    if sdp.is_empty() || sdp.len() > MAX_SDP {
        return Err("sdp size");
    }
    if sdp.chars().any(|c| c.is_control() && c != '\r' && c != '\n') {
        return Err("sdp has control characters");
    }
    Ok(())
}

/// The TURN servers of the configuration: schemes and sizes, no control characters.
pub(super) fn ice_servers(servers: &[IceServer]) -> Check {
    for s in servers {
        let urls = !s.urls.is_empty() && s.urls.len() <= 8;
        let urls = urls && s.urls.iter().all(|u| u.len() <= 512 && plain(u) && !u.contains(' ') && ["turn:", "turns:", "stun:"].iter().any(|p| u.starts_with(p)));
        if !urls || s.username.len() > 1024 || s.credential.len() > 1024 || !plain(&s.username) || !plain(&s.credential) {
            return Err("ice server");
        }
    }
    Ok(())
}

fn hex_pairs(value: &str, bytes: usize) -> bool {
    let pairs: Vec<&str> = value.split(':').collect();
    pairs.len() == bytes && pairs.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A fingerprint line value: a hash name and every byte of that hash.
fn fingerprint_ok(value: &str) -> Check {
    let Some((algorithm, hash)) = value.split_once(' ') else { return Err("fingerprint incomplete") };
    let bytes = match algorithm.to_ascii_lowercase().as_str() {
        "sha-1" => 20,
        "sha-256" => 32,
        "sha-384" => 48,
        "sha-512" => 64,
        _ => return Err("fingerprint algorithm"),
    };
    if hex_pairs(hash, bytes) { Ok(()) } else { Err("fingerprint incomplete") }
}

/// The fields of a candidate line value (after `candidate:`) libwebrtc parses: foundation, component, transport,
/// priority, address, port, `typ` and a known type.
pub(super) fn candidate_ok(value: &str) -> bool {
    let f: Vec<&str> = value.split_whitespace().collect();
    f.len() >= 8
        && plain(value)
        && f[1].parse::<u8>().is_ok()
        && f[2].bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')
        && f[3].parse::<u64>().is_ok()
        && f[4].len() <= 255
        && f[5].parse::<u16>().is_ok()
        && f[6] == "typ"
        && ["host", "srflx", "prflx", "relay"].contains(&f[7])
}

/// The candidates the local peer gathered, each as the value after `candidate:`: the well formed ones, each once, in
/// the order they came.
pub(super) fn gathered(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for line in raw {
        let value = line.trim().trim_start_matches("a=").strip_prefix("candidate:").unwrap_or("");
        let line = format!("candidate:{value}");
        if candidate_ok(value) && !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

/// Whether the candidates hold a UDP relay and a UDP reflexive candidate.
pub(super) fn kinds(candidates: &[String]) -> (bool, bool) {
    let (mut relay, mut reflexive) = (false, false);
    for c in candidates {
        let f: Vec<&str> = c.split_whitespace().collect();
        if f.len() >= 8 && f[2].eq_ignore_ascii_case("udp") {
            relay |= f[7] == "relay";
            reflexive |= f[7] == "srflx";
        }
    }
    (relay, reflexive)
}

fn attr<'a>(section: &[&'a str], name: &str) -> Option<&'a str> {
    let prefix = format!("a={name}:");
    section.iter().find_map(|l| l.strip_prefix(prefix.as_str()))
}

/// The static payload types of the audio codecs of this client, which an offer may leave without an rtpmap.
fn implicit(pt: &str) -> Option<&'static str> {
    match pt {
        "0" => Some("PCMU"),
        "8" => Some("PCMA"),
        "9" => Some("G722"),
        _ => None,
    }
}

/// The standard SDP a dialect conversion produced, checked before libwebrtc is given it: a live audio section that
/// offers a codec this client speaks, ICE credentials of the sizes libwebrtc takes, a whole fingerprint, well formed
/// candidates.
pub(super) fn description(standard: &str) -> Check {
    text(standard)?;
    let lines: Vec<&str> = standard.split('\n').map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty()).collect();
    let Some(start) = lines.iter().position(|l| l.starts_with("m=audio ")) else { return Err("no audio section") };
    let m: Vec<&str> = lines[start].split_whitespace().collect();
    if m.len() < 4 || !m[1].parse::<u16>().is_ok_and(|p| p != 0) {
        return Err("audio section declined");
    }
    let end = lines[start + 1..].iter().position(|l| l.starts_with("m=")).map_or(lines.len(), |p| start + 1 + p);
    let audio = &lines[start..end];
    let names: Vec<&str> = audio.iter().filter_map(|l| l.strip_prefix("a=rtpmap:")).collect();
    let supported = m[3..].iter().any(|pt| {
        let named = names.iter().find_map(|n| n.strip_prefix(*pt).and_then(|r| r.strip_prefix(' ')));
        let name = named.map(|n| n.split('/').next().unwrap_or("")).or_else(|| implicit(pt));
        name.is_some_and(|n| CODECS.iter().any(|c| c.eq_ignore_ascii_case(n)))
    });
    if !supported {
        return Err("no codec this client speaks");
    }
    for line in &lines {
        if let Some(value) = line.strip_prefix("a=fingerprint:") {
            fingerprint_ok(value)?;
        }
    }
    let from = |name: &str| attr(audio, name).or_else(|| attr(&lines[..start], name));
    match from("fingerprint") {
        Some(value) => fingerprint_ok(value)?,
        None => return Err("fingerprint missing"),
    }
    let sized = |value: Option<&str>, low: usize| value.is_some_and(|v| v.len() >= low && v.len() <= 256 && !v.contains(' '));
    if !sized(from("ice-ufrag"), 4) || !sized(from("ice-pwd"), 22) {
        return Err("ice credentials");
    }
    if lines.iter().filter_map(|l| l.strip_prefix("a=candidate:")).any(|c| !candidate_ok(c)) {
        return Err("candidate malformed");
    }
    Ok(())
}

/// The SSRC and cname of the stream the local SDP sends: the audio section must be live, the first `a=ssrc` with a cname
/// is taken and both must be fit to be written back into an answer.
pub(super) fn local_stream(local: &str) -> Result<(u32, String), &'static str> {
    text(local)?;
    let live = local
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .find(|l| l.starts_with("m=audio "))
        .is_some_and(|l| l.split_whitespace().nth(1).and_then(|p| p.parse::<u16>().ok()).is_some_and(|p| p != 0));
    if !live {
        return Err("local audio section declined");
    }
    match sdp::local_ssrc(local) {
        Some((ssrc, cname)) if ssrc != 0 && !cname.is_empty() && cname.len() <= 64 && cname.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_.:-".contains(&b)) => {
            Ok((ssrc, cname))
        }
        _ => Err("local stream"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calling::sdp::fixtures;
    use crate::calling::testkit::whole_offer;

    fn converted(ngc: &str) -> String {
        sdp::from_ngc_offer(ngc).expect("audio").sdp
    }

    #[test]
    fn a_whole_offer_passes_and_the_cut_fixture_fingerprint_is_refused() {
        assert_eq!(description(&converted(&whole_offer())), Ok(()));
        assert_eq!(description(&converted(fixtures::DESKTOP_OFFER)), Err("fingerprint incomplete"));
    }

    #[test]
    fn an_offer_with_no_codec_of_this_client_is_refused_for_that_reason() {
        let mut only_unknown = whole_offer().replace("RTP/SAVP 109 102 9 0 8 101", "RTP/SAVP 109");
        only_unknown = only_unknown.replace("a=rtpmap:102 opus/48000/2\r\n", "").replace("a=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\n", "");
        assert_eq!(description(&converted(&only_unknown)), Err("no codec this client speaks"));
        let implicit_only = whole_offer().replace("RTP/SAVP 109 102 9 0 8 101", "RTP/SAVP 109 9").replace("a=rtpmap:102 opus/48000/2\r\n", "").replace("a=rtpmap:9 G722/8000\r\n", "");
        assert_eq!(description(&converted(&implicit_only)), Ok(()), "a static payload type needs no rtpmap");
    }

    #[test]
    fn fingerprints_candidates_and_credentials_are_checked_whole() {
        let ok = converted(&whole_offer());
        let cut = ok.replace("a=fingerprint:sha-256 ", "a=fingerprint:sha-512 ");
        assert_eq!(description(&cut), Err("fingerprint incomplete"));
        assert_eq!(description(&ok.replace("a=fingerprint:sha-256 ", "a=fingerprint:md5 ")), Err("fingerprint algorithm"));
        assert_eq!(description(&ok.replace("a=ice-pwd:9XmA2vnKbfzRxIqWp0bLtnCs", "a=ice-pwd:short")), Err("ice credentials"));
        assert_eq!(description(&ok.replace("a=ice-ufrag:Ge7I", "a=ice-ufrag:abc")), Err("ice credentials"));
        let bad = ok.replace("a=end-of-candidates", "a=candidate:1 1 udp x 1.2.3.4 99 typ host\r\na=end-of-candidates");
        assert_eq!(description(&bad), Err("candidate malformed"));
        assert_eq!(description(&ok.replace("m=audio 3480", "m=audio 0")), Err("audio section declined"));
        assert_eq!(description(""), Err("sdp size"));
        assert_eq!(description(&ok.replace("s=-", "s=\u{0}")), Err("sdp has control characters"));
        assert_eq!(description(&"a".repeat(MAX_SDP + 1)), Err("sdp size"));
    }

    #[test]
    fn gathered_candidates_are_well_formed_and_each_appears_once() {
        let a = "candidate:1 1 udp 2122260223 172.17.0.2 41234 typ host generation 0".to_owned();
        let raw = [a.clone(), format!("a={a}"), "candidate:".to_owned(), "candidate:2 1 udp".to_owned(), "candidate:3 1 udp 9 1.2.3.4 70000 typ host".to_owned(), "x".to_owned()];
        assert_eq!(gathered(&raw), [a]);
    }

    #[test]
    fn candidate_kinds_are_read_for_udp_only() {
        let relay = "candidate:1 1 udp 1 1.2.3.4 5 typ relay raddr 0.0.0.0 rport 0".to_owned();
        let srflx = "candidate:2 1 udp 1 1.2.3.4 5 typ srflx".to_owned();
        let tcp = "candidate:3 1 tcp 1 1.2.3.4 5 typ relay".to_owned();
        assert_eq!(kinds(std::slice::from_ref(&relay)), (true, false));
        assert_eq!(kinds(&[srflx.clone(), tcp.clone()]), (false, true));
        assert_eq!(kinds(&[tcp]), (false, false));
        assert_eq!(kinds(&[relay, srflx]), (true, true));
    }

    #[test]
    fn ice_servers_take_turn_urls_and_no_control_characters() {
        let server = |url: &str, user: &str| IceServer { urls: vec![url.to_owned()], username: user.to_owned(), credential: "c".to_owned() };
        assert_eq!(ice_servers(&[server("turn:52.1.1.1:3478?transport=udp", "u")]), Ok(()));
        assert_eq!(ice_servers(&[]), Ok(()));
        for bad in [server("http://x", "u"), server("turn:a b", "u"), server("turn:x\n", "u"), server("turn:x", "u\u{0}"), IceServer { urls: vec![], username: String::new(), credential: String::new() }] {
            assert_eq!(ice_servers(&[bad]), Err("ice server"));
        }
    }

    #[test]
    fn the_local_stream_needs_a_live_audio_section_and_a_fit_cname() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ssrc:1234 cname:abc_DEF-1\r\na=ssrc:1234 msid:x y\r\n";
        assert_eq!(local_stream(sdp), Ok((1234, "abc_DEF-1".to_owned())));
        assert_eq!(local_stream(&sdp.replace("m=audio 9", "m=audio 0")), Err("local audio section declined"));
        assert_eq!(local_stream(&sdp.replace("cname:abc_DEF-1", "cname:a b")), Err("local stream"));
        assert_eq!(local_stream(&sdp.replace("a=ssrc:1234 cname", "a=ssrc:0 cname")), Err("local stream"));
        assert_eq!(local_stream("v=0\r\n"), Err("local audio section declined"));
        assert_eq!(local_stream(""), Err("sdp size"));
    }
}
