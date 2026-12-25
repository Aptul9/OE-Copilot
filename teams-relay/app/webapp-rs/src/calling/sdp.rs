//! The SDP dialect of Teams calling (content type application/sdp-ngc-1.0) and the standard SDP of WebRTC. The Teams
//! web stack turns the browser's offer into that dialect before it goes to the call controller, and the answer back:
//! RTP/SAVP for UDP/TLS/RTP/SAVPF, the relay candidate as the address of the stream, the SSRC as a range, a label per
//! stream, TCP candidates as tcp-act/tcp-pass, the URIs of some header extensions with backslashes. Only audio is
//! offered here: the video streams and the data stream are declined in the offer, as an audio-only client does.

/// The lines of an SDP, without their line ends.
fn lines(sdp: &str) -> Vec<&str> {
    sdp.split('\n').map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty()).collect()
}

/// The session part and each media section of an SDP, as lines.
fn sections(sdp: &str) -> (Vec<&str>, Vec<Vec<&str>>) {
    let mut session = vec![];
    let mut media: Vec<Vec<&str>> = vec![];
    for l in lines(sdp) {
        if l.starts_with("m=") {
            media.push(vec![l]);
        } else if let Some(m) = media.last_mut() {
            m.push(l);
        } else {
            session.push(l);
        }
    }
    (session, media)
}

fn attr<'a>(section: &[&'a str], name: &str) -> Option<&'a str> {
    let prefix = format!("a={name}:");
    section.iter().find_map(|l| l.strip_prefix(prefix.as_str()))
}

fn attrs<'a>(section: &[&'a str], name: &str) -> Vec<&'a str> {
    let prefix = format!("a={name}:");
    section.iter().filter_map(|l| l.strip_prefix(prefix.as_str())).collect()
}

const DIRECTIONS: [&str; 4] = ["a=sendrecv", "a=sendonly", "a=recvonly", "a=inactive"];

fn direction(section: &[&str]) -> Option<&'static str> {
    section.iter().find_map(|l| DIRECTIONS.into_iter().find(|d| l == d))
}

/// The direction of a media section: its own line, else the session line, else sendrecv.
fn effective_direction(session: &[&str], section: &[&str]) -> &'static str {
    direction(section).or_else(|| direction(session)).unwrap_or("a=sendrecv")
}

/// A section whose m-line carries a port other than 0.
fn is_live(section: &[&str]) -> bool {
    section[0].split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()).is_some_and(|p| p != 0)
}

fn is_live_audio(section: &[&str]) -> bool {
    section[0].starts_with("m=audio ") && is_live(section)
}

fn is_data(section: &[&str]) -> bool {
    section[0].starts_with("m=x-data ") || section[0].starts_with("m=application ")
}

/// A candidate line (a=candidate:...) as its fields.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub foundation: String,
    pub component: String,
    pub transport: String,
    pub priority: u64,
    pub ip: String,
    pub port: u16,
    pub kind: String,
    pub raddr: Option<(String, u16)>,
    pub tcptype: Option<String>,
}

impl Candidate {
    pub fn parse(value: &str) -> Option<Candidate> {
        let f: Vec<&str> = value.split_whitespace().collect();
        if f.len() < 8 || f[6] != "typ" {
            return None;
        }
        let mut c = Candidate {
            foundation: f[0].into(),
            component: f[1].into(),
            transport: f[2].to_lowercase(),
            priority: f[3].parse().ok()?,
            ip: f[4].into(),
            port: f[5].parse().ok()?,
            kind: f[7].into(),
            raddr: None,
            tcptype: None,
        };
        let mut i = 8;
        while i + 1 < f.len() {
            match f[i] {
                "raddr" => c.raddr = Some((f[i + 1].into(), f.get(i + 3).and_then(|p| p.parse().ok()).unwrap_or(0))),
                "tcptype" => c.tcptype = Some(f[i + 1].into()),
                _ => {}
            }
            i += if f[i] == "raddr" { 4 } else { 2 };
        }
        // the dialect writes the TCP type into the transport
        match c.transport.as_str() {
            "tcp-act" => (c.transport, c.tcptype) = ("tcp".into(), Some("active".into())),
            "tcp-pass" => (c.transport, c.tcptype) = ("tcp".into(), Some("passive".into())),
            "tcp-so" => (c.transport, c.tcptype) = ("tcp".into(), Some("so".into())),
            _ => {}
        }
        Some(c)
    }

    fn tail(&self) -> String {
        self.raddr.as_ref().map(|(a, p)| format!(" raddr {a} rport {p}")).unwrap_or_default()
    }

    /// As the dialect writes it.
    pub fn ngc(&self) -> String {
        let transport = match (self.transport.as_str(), self.tcptype.as_deref()) {
            ("tcp", Some("active")) => "tcp-act".to_string(),
            ("tcp", Some("passive")) => "tcp-pass".to_string(),
            (t, _) => t.to_string(),
        };
        format!("{} {} {} {} {} {} typ {}{}", self.foundation, self.component, transport, self.priority, self.ip, self.port, self.kind, self.tail())
    }

    /// As standard SDP writes it.
    pub fn standard(&self) -> String {
        let tcp = self.tcptype.as_ref().map(|t| format!(" tcptype {t}")).unwrap_or_default();
        format!("{} {} {} {} {} {} typ {}{}{tcp}", self.foundation, self.component, self.transport, self.priority, self.ip, self.port, self.kind, self.tail())
    }
}

/// The address the stream is announced at in the dialect: the relay candidate, else the reflexive one, else a host
/// address (as the Teams stack picks it).
fn default_address(candidates: &[Candidate]) -> Option<&Candidate> {
    let udp = |kind: &str| candidates.iter().filter(|c| c.transport == "udp" && c.kind == kind && c.ip.contains('.')).max_by_key(|c| c.priority);
    udp("relay").or_else(|| udp("srflx")).or_else(|| udp("host"))
}

/// Header extensions whose URI the dialect writes with backslashes.
const BACKSLASHED: [&str; 2] =
    ["http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time", "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"];

fn ngc_extmap(value: &str) -> String {
    let (id, uri) = value.split_once(' ').unwrap_or((value, ""));
    if BACKSLASHED.contains(&uri) { format!("{id} {}", uri.replace('/', "\\")) } else { value.to_string() }
}

fn standard_extmap(value: &str) -> String {
    let (id, uri) = value.split_once(' ').unwrap_or((value, ""));
    if uri.starts_with("http:\\") { format!("{id} {}", uri.replace('\\', "/")) } else { value.to_string() }
}

/// What the dialect offer needs besides the standard offer: the label of the stream and its SSRC.
pub struct OfferExtras {
    pub ssrc: u32,
    pub cname: String,
}

/// The standard offer of the peer connection (ICE gathered) in the dialect, as an audio-only Teams client sends it.
/// None when it has no audio or no candidate.
pub fn to_ngc(offer: &str, extras: &OfferExtras) -> Option<String> {
    ngc(offer, extras, None)
}

/// The standard answer of the peer connection to `offer` (a dialect offer) in the dialect. An answer has the m-lines of
/// the offer in its order, with its mids: Teams desktop and mobile offer audio_0 and video_1 and end the call on any
/// other shape (callEnd 406/4122 FinalAnswerError, 2026-11-15); the streams other than audio are declined (port 0).
pub fn to_ngc_answer(answer: &str, extras: &OfferExtras, offer: &str) -> Option<String> {
    ngc(answer, extras, Some(offer))
}

/// A stream of the offer an audio-only answer declines: its m-line with port 0, its mid and label.
fn declined(section: &[&str]) -> Vec<String> {
    let mut f: Vec<&str> = section[0].split_whitespace().collect();
    if f.len() > 1 {
        f[1] = "0";
    }
    let mut o = vec![f.join(" ")];
    for name in ["mid", "label"] {
        if let Some(v) = attr(section, name) {
            o.push(format!("a={name}:{v}"));
        }
    }
    o
}

fn ngc(local: &str, extras: &OfferExtras, offer: Option<&str>) -> Option<String> {
    // the m-lines around the audio: those of the offer answered, else the streams an audio-only Teams web offer declines
    let offered = offer.map(sections).map(|(_, m)| m).unwrap_or_default();
    let audio_at = offered.iter().position(|m| m[0].starts_with("m=audio ") && !m[0].starts_with("m=audio 0 "));
    let mid = audio_at.and_then(|i| attr(&offered[i], "mid")).unwrap_or("0");
    let (session, media) = sections(local);
    let audio = media.iter().find(|m| m[0].starts_with("m=audio "))?;
    let candidates: Vec<Candidate> = attrs(audio, "candidate").into_iter().chain(attrs(&session, "candidate")).filter_map(Candidate::parse).collect();
    let at = default_address(&candidates)?;
    let from = |name: &str| attr(audio, name).or_else(|| attr(&session, name));
    let pts: Vec<&str> = audio[0].split_whitespace().skip(3).collect();
    let origin = session.iter().find(|l| l.starts_with("o=")).copied().unwrap_or("o=- 0 2 IN IP4 127.0.0.1");
    let mut o = vec![
        "v=0".to_string(),
        origin.to_string(),
        "s=-".into(),
        "b=CT:7000".into(),
        "t=0 0".into(),
        "a=msid-semantic: WMS *".into(),
        format!("a=group:BUNDLE {mid}"),
    ];
    if let Some(i) = audio_at {
        for m in &offered[..i] {
            o.extend(declined(m));
        }
    }
    o.extend([
        format!("m=audio {} RTP/SAVP {}", at.port, pts.join(" ")),
        format!("c=IN IP4 {}", at.ip),
        "a=x-signaling-fb:* x-message app recv:dsh".into(),
        format!("a=x-ssrc-range:{0}-{0}", extras.ssrc),
    ]);
    for pt in &pts {
        if let Some(map) = attrs(audio, "rtpmap").into_iter().find(|m| m.split_whitespace().next() == Some(*pt)) {
            o.push(format!("a=rtpmap:{map}"));
        }
    }
    for pt in &pts {
        if let Some(fmtp) = attrs(audio, "fmtp").into_iter().find(|m| m.split_whitespace().next() == Some(*pt)) {
            o.push(format!("a=fmtp:{fmtp}"));
        }
    }
    o.push(format!("a=rtcp:{}", at.port));
    for e in attrs(audio, "extmap") {
        o.push(format!("a=extmap:{}", ngc_extmap(e)));
    }
    o.push(format!("a=setup:{}", from("setup").unwrap_or("actpass")));
    o.push(format!("a=mid:{mid}"));
    o.push(if offer.is_some() { effective_direction(&session, audio) } else { "a=sendrecv" }.into());
    o.push(format!("a=ice-ufrag:{}", from("ice-ufrag")?));
    o.push(format!("a=ice-pwd:{}", from("ice-pwd")?));
    o.push(format!("a=fingerprint:{}", from("fingerprint")?));
    for c in candidates.iter().filter(|c| c.transport == "udp") {
        o.push(format!("a=candidate:{}", c.ngc()));
    }
    o.push("a=ice-options:trickle".into());
    o.push(format!("a=ssrc:{} cname:{}", extras.ssrc, extras.cname));
    o.push("a=rtcp-mux".into());
    o.push("a=label:main-audio".into());
    match audio_at {
        Some(i) => {
            for m in &offered[i + 1..] {
                o.extend(declined(m));
            }
        }
        // the streams an audio-only client declines
        None => {
            for (m, label) in
                [("m=video 0 RTP/SAVP 39 40", "main-video"), ("m=video 0 RTP/SAVP 39 40", "applicationsharing-video"), ("m=x-data 0 RTP/SAVP 127 126", "data")]
            {
                o.push(m.into());
                o.push(format!("a=label:{label}"));
            }
        }
    }
    Some(o.join("\r\n") + "\r\n")
}

/// The audio of a dialect answer: the remote SSRC (x-ssrc-range) and the payload types in the order the far end
/// prefers them.
#[derive(Debug, PartialEq)]
pub struct Answered {
    pub sdp: String,
    pub ssrc: Option<u32>,
    pub payload_types: Vec<u8>,
}

/// A dialect answer as the standard SDP of an audio-only peer connection whose audio has mid "0". None when it accepts
/// no audio.
pub fn from_ngc(ngc: &str) -> Option<Answered> {
    standard(ngc, "active", 0)
}

/// A dialect offer as the standard SDP of an audio-only peer connection. The offers of Teams desktop and mobile carry
/// no a=setup: they take either DTLS role, as actpass says.
pub fn from_ngc_offer(ngc: &str) -> Option<Answered> {
    from_ngc_offer_at(ngc, 1)
}

/// `from_ngc_offer` with the version of the session description, which grows with every offer of a call.
pub fn from_ngc_offer_at(ngc: &str, version: u64) -> Option<Answered> {
    standard(ngc, "actpass", version)
}

fn standard(ngc: &str, setup: &str, version: u64) -> Option<Answered> {
    let (session, media) = sections(ngc);
    let audio = media.iter().find(|m| m[0].starts_with("m=audio ") && !m[0].starts_with("m=audio 0 "))?;
    let m: Vec<&str> = audio[0].split_whitespace().collect();
    let port = m.get(1)?;
    let pts: Vec<&str> = m.iter().skip(3).copied().collect();
    let c = audio.iter().chain(session.iter()).find_map(|l| l.strip_prefix("c="))?;
    let from = |name: &str| attr(audio, name).or_else(|| attr(&session, name));
    let ssrc = from("x-ssrc-range").and_then(|r| r.split('-').next()).and_then(|s| s.parse().ok());
    let mut o = vec![
        "v=0".to_string(),
        format!("o=- 1 {version} IN IP4 127.0.0.1"),
        "s=-".into(),
        "t=0 0".into(),
        "a=group:BUNDLE 0".into(),
        "a=msid-semantic: WMS *".into(),
        format!("m=audio {port} UDP/TLS/RTP/SAVPF {}", pts.join(" ")),
        format!("c={c}"),
    ];
    if let Some(rtcp) = attr(audio, "rtcp") {
        o.push(format!("a=rtcp:{rtcp}"));
    }
    o.push(format!("a=ice-ufrag:{}", from("ice-ufrag")?));
    o.push(format!("a=ice-pwd:{}", from("ice-pwd")?));
    if session.iter().chain(audio.iter()).any(|l| *l == "a=ice-lite") {
        o.push("a=ice-lite".into());
    }
    o.push(format!("a=fingerprint:{}", from("fingerprint")?));
    o.push(format!("a=setup:{}", from("setup").unwrap_or(setup)));
    o.push("a=mid:0".into());
    o.push(effective_direction(&session, audio).into());
    o.push("a=rtcp-mux".into());
    for map in attrs(audio, "rtpmap") {
        o.push(format!("a=rtpmap:{map}"));
    }
    for fmtp in attrs(audio, "fmtp") {
        o.push(format!("a=fmtp:{fmtp}"));
    }
    if let Some(p) = attr(audio, "ptime") {
        o.push(format!("a=ptime:{p}"));
    }
    for e in attrs(audio, "extmap") {
        o.push(format!("a=extmap:{}", standard_extmap(e)));
    }
    for c in attrs(audio, "candidate").into_iter().filter_map(Candidate::parse) {
        o.push(format!("a=candidate:{}", c.standard()));
    }
    o.push("a=end-of-candidates".into());
    if let Some(s) = ssrc {
        o.push(format!("a=ssrc:{s} cname:teams-{s}"));
    }
    Some(Answered { sdp: o.join("\r\n") + "\r\n", ssrc, payload_types: pts.iter().filter_map(|p| p.parse().ok()).collect() })
}

/// Whether the far end holds the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Active,
    Remote,
}

/// Remote when the offer has a live section other than data and every such section is inactive: a receive-only line is
/// a one way call, not a hold.
pub fn hold_of(ngc: &str) -> Hold {
    let (session, media) = sections(ngc);
    let mut live = media.iter().filter(|m| is_live(m) && !is_data(m)).peekable();
    if live.peek().is_some() && live.all(|m| effective_direction(&session, m) == "a=inactive") { Hold::Remote } else { Hold::Active }
}

/// Whether the local side of a standard answer sends: its audio section is live and its direction sendrecv or sendonly.
pub fn local_can_send(standard_answer: &str) -> bool {
    let (session, media) = sections(standard_answer);
    media.iter().find(|m| m[0].starts_with("m=audio ")).is_some_and(|m| is_live(m) && matches!(effective_direction(&session, m), "a=sendrecv" | "a=sendonly"))
}

/// Whether the dialect answer has the sections of the offer in its order, the audio live with the mid of the offer and
/// every other one declined as `to_ngc_answer` writes it.
pub fn declines_every_other_line(offer_ngc: &str, answer_ngc: &str) -> bool {
    let (_, offered) = sections(offer_ngc);
    let (_, answered) = sections(answer_ngc);
    let Some(audio_at) = offered.iter().position(|m| is_live_audio(m)) else {
        return false;
    };
    offered.len() == answered.len()
        && offered.iter().zip(&answered).enumerate().all(|(i, (o, a))| {
            if i == audio_at {
                is_live_audio(a) && attr(a, "mid") == Some(attr(o, "mid").unwrap_or("0"))
            } else {
                declined(o).iter().map(String::as_str).eq(a.iter().copied())
            }
        })
}

/// A candidate line whose address is an mDNS name.
fn is_local_candidate(line: &str) -> bool {
    line.strip_prefix("a=candidate:").and_then(|c| c.split_whitespace().nth(4)).is_some_and(|ip| ip.to_lowercase().ends_with(".local"))
}

/// The standard SDP with the candidates in its audio section, after the last one it has or else before its direction.
/// Addresses of the form name.local are dropped, `complete` closes the section with a=end-of-candidates.
pub fn with_candidates(sdp: &str, candidates: &[String], complete: bool) -> String {
    let all = lines(sdp);
    let Some(start) = all.iter().position(|l| is_live_audio(&[*l])) else {
        return sdp.to_string();
    };
    let end = all[start + 1..].iter().position(|l| l.starts_with("m=")).map_or(all.len(), |p| start + 1 + p);
    let mut section: Vec<String> =
        all[start + 1..end].iter().filter(|l| !is_local_candidate(l) && !(complete && **l == "a=end-of-candidates")).map(|l| l.to_string()).collect();
    let fresh: Vec<String> = candidates
        .iter()
        .map(|c| format!("a={}", c.strip_prefix("a=").unwrap_or(c)))
        .filter(|l| l.starts_with("a=candidate:") && !l.chars().any(char::is_control) && !is_local_candidate(l) && !section.contains(l))
        .collect();
    let at = section
        .iter()
        .rposition(|l| l.starts_with("a=candidate:"))
        .map(|i| i + 1)
        .or_else(|| section.iter().position(|l| DIRECTIONS.contains(&l.as_str())))
        .or_else(|| section.iter().position(|l| l == "a=end-of-candidates"))
        .unwrap_or(section.len());
    let tail = section.split_off(at);
    section.extend(fresh);
    section.extend(tail);
    if complete {
        section.push("a=end-of-candidates".into());
    }
    let mut o: Vec<String> = all[..=start].iter().map(|l| l.to_string()).collect();
    o.extend(section);
    o.extend(all[end..].iter().map(|l| l.to_string()));
    o.join("\r\n") + "\r\n"
}

/// The SSRC and cname of the first a=ssrc line with a cname in the audio section.
pub fn local_ssrc(sdp: &str) -> Option<(u32, String)> {
    let (_, media) = sections(sdp);
    let audio = media.iter().find(|m| m[0].starts_with("m=audio "))?;
    let (id, cname) = attrs(audio, "ssrc").into_iter().find_map(|v| {
        let (id, rest) = v.split_once(' ')?;
        Some((id, rest.trim().strip_prefix("cname:")?.trim()))
    })?;
    if cname.is_empty() {
        return None;
    }
    Some((id.parse().ok()?, cname.to_string()))
}

/// The answer of this side takes the DTLS server role: a=setup:active of the live audio section becomes passive.
pub fn answer_as_dtls_server(sdp: &str) -> String {
    let mut audio = false;
    let mut o = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare.starts_with("m=") {
            audio = bare.starts_with("m=audio ") && is_live(&[bare]);
        }
        if audio && bare == "a=setup:active" {
            o.push_str("a=setup:passive");
            o.push_str(&line[bare.len()..]);
        } else {
            o.push_str(line);
        }
    }
    o
}

/// Recorded SDP texts shared by the unit tests and the native proof gate.
#[cfg(test)]
pub(crate) mod fixtures {
    /// The answer of Microsoft's test-call service in the trace of 2026-11-15 (slot 1, echo call).
    pub const ECHO_ANSWER: &str = "v=0\r\no=- 207904 0 IN IP4 127.0.0.1\r\ns=session\r\nc=IN IP4 52.112.232.99\r\nb=CT:10000000\r\nt=0 0\r\nm=audio 50497 RTP/SAVP 120 9 0 8 13 101\r\nc=IN IP4 52.112.232.99\r\na=x-signaling-fb:* x-message app send:dsh\r\na=rtcp:50497\r\na=setup:passive\r\na=ice-ufrag:/Nyf\r\na=ice-pwd:UVOLpLaFP8Xh3NyMMleCrOhx\r\na=rtcp-mux\r\na=candidate:1 1 UDP 2130705918 52.112.232.99 50497 typ srflx raddr 10.128.65.160 rport 50497\r\na=candidate:2 1 tcp-act 2121006078 52.112.232.99 50001 typ srflx raddr 10.128.65.160 rport 50001\r\na=candidate:3 1 UDP 1258289662 52.114.233.161 3479 typ relay raddr 52.112.232.99 rport 50497 MTURNID 5250106049773094678\r\na=candidate:4 1 tcp-pass 1248196606 52.114.231.39 50755 typ relay raddr 52.112.232.99 rport 8129\r\na=label:main-audio\r\na=mid:0\r\na=rtpmap:120 CN/48000\r\na=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:13 CN/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16\r\na=ptime:20\r\na=fingerprint:sha-256 F8:A5:B5:A1:E7:01:F0:63:04:77:64:CC:D1:41:65:C0:36:3A:0F:A2:39:84:34:BF:AF:6C:E2:00:44:F3:F9:2C\r\na=extmap:2 http:\\\\www.webrtc.org\\experiments\\rtp-hdrext\\abs-send-time\r\na=x-ssrc-range:1000-1000\r\nm=video 0 RTP/SAVP 39 40\r\nm=video 0 RTP/SAVP 39 40\r\nm=x-data 0 RTP/SAVP 127 126\r\n";

    /// The offer of Teams desktop on a call to this client (2026-11-15, between two organizations), cut to what the answer reads:
    /// audio_0 and video_1 bundled, no a=setup.
    pub const DESKTOP_OFFER: &str = "v=0\r\no=- 0 0 IN IP4 52.114.250.1\r\ns=session\r\nc=IN IP4 52.114.250.1\r\nb=CT:4000\r\nt=0 0\r\na=group:BUNDLE audio_0 video_1\r\nm=audio 3480 RTP/SAVP 109 102 9 0 8 101\r\na=x-ssrc-range:46224-46224\r\na=label:main-audio\r\na=ice-ufrag:Ge7I\r\na=ice-pwd:9XmA2vnKbfzRxIqWp0bLtnCs\r\na=candidate:10 1 UDP 1258286591 52.114.250.1 3480 typ relay raddr 151.46.158.178 rport 50450 MTURNID 677281832445125534\r\na=candidate:9 1 UDP 1694494206 151.46.158.178 50450 typ srflx raddr 192.168.8.166 rport 50008\r\na=fingerprint:sha-256 B5:0F:53\r\na=mid:audio_0\r\na=rtcp-mux\r\na=rtpmap:109 SATINFB/48000/2\r\na=rtpmap:102 opus/48000/2\r\na=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\nm=video 3480 RTP/SAVP 119 100\r\nc=IN IP4 52.114.239.83\r\na=x-ssrc-range:24589-24688\r\na=label:main-video\r\na=mid:video_1\r\na=recvonly\r\na=rtcp-mux\r\n";

    /// A libwebrtc answer to the desktop offer: audio only, mid 0, DTLS server.
    pub const STANDARD_ANSWER: &str = "v=0\r\no=- 7 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 CC:DD\r\na=group:BUNDLE 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 102 9 0 8\r\nc=IN IP4 0.0.0.0\r\na=setup:passive\r\na=mid:0\r\na=ice-ufrag:us\r\na=ice-pwd:pw\r\na=rtcp-mux\r\na=rtpmap:102 opus/48000/2\r\na=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=candidate:1 1 udp 2130706431 172.25.0.2 34841 typ host\r\na=candidate:2 1 udp 1694498815 217.76.49.98 52747 typ srflx raddr 0.0.0.0 rport 52747\r\na=candidate:3 1 udp 16777215 52.114.251.152 50763 typ relay raddr 0.0.0.0 rport 40000\r\na=sendrecv\r\n";
}

#[cfg(test)]
mod tests {
    use super::fixtures::{DESKTOP_OFFER, ECHO_ANSWER, STANDARD_ANSWER};
    use super::*;

    #[test]
    fn the_answer_of_teams_as_standard_sdp() {
        let a = from_ngc(ECHO_ANSWER).expect("audio");
        assert_eq!(a.ssrc, Some(1000));
        assert_eq!(a.payload_types, [120, 9, 0, 8, 13, 101]);
        let s = &a.sdp;
        assert!(s.contains("m=audio 50497 UDP/TLS/RTP/SAVPF 120 9 0 8 13 101\r\nc=IN IP4 52.112.232.99\r\n"), "{s}");
        assert!(s.contains("a=setup:passive\r\na=mid:0\r\na=sendrecv\r\na=rtcp-mux\r\n"));
        assert!(s.contains("a=candidate:1 1 udp 2130705918 52.112.232.99 50497 typ srflx raddr 10.128.65.160 rport 50497\r\n"));
        assert!(s.contains("a=candidate:3 1 udp 1258289662 52.114.233.161 3479 typ relay raddr 52.112.232.99 rport 50497\r\n"), "MTURNID dropped");
        assert!(s.contains("a=candidate:2 1 tcp 2121006078 52.112.232.99 50001 typ srflx raddr 10.128.65.160 rport 50001 tcptype active\r\n"));
        assert!(s.contains("a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n"));
        assert!(s.contains("a=ssrc:1000 cname:teams-1000\r\n") && !s.contains("m=video"));
        assert!(from_ngc("v=0\r\nm=audio 0 RTP/SAVP 0\r\n").is_none());
    }

    #[test]
    fn a_standard_offer_as_the_offer_of_an_audio_only_teams_client() {
        let offer = "v=0\r\no=- 123 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 AA:BB\r\na=group:BUNDLE 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 9 0\r\nc=IN IP4 0.0.0.0\r\na=setup:actpass\r\na=mid:0\r\na=ice-ufrag:uf\r\na=ice-pwd:pw\r\na=rtcp-mux\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\na=extmap:1 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\na=ssrc:42 cname:x\r\na=candidate:1 1 udp 2130706431 172.17.0.2 40000 typ host\r\na=candidate:2 1 udp 1694498815 217.76.49.98 40000 typ srflx raddr 172.17.0.2 rport 40000\r\na=candidate:3 1 udp 16777215 52.112.172.93 58225 typ relay raddr 217.76.49.98 rport 40000\r\na=candidate:4 1 tcp 1518280447 172.17.0.2 9 typ host tcptype active\r\na=end-of-candidates\r\na=sendrecv\r\n";
        let ngc = to_ngc(offer, &OfferExtras { ssrc: 42, cname: "x".into() }).expect("ngc");
        let l: Vec<&str> = ngc.split("\r\n").collect();
        assert!(l.contains(&"m=audio 58225 RTP/SAVP 111 9 0") && l.contains(&"c=IN IP4 52.112.172.93"), "relay is the address: {ngc}");
        assert!(l.contains(&"a=x-ssrc-range:42-42") && l.contains(&"a=label:main-audio") && l.contains(&"a=rtcp:58225"));
        assert!(l.contains(&"a=fingerprint:sha-256 AA:BB") && l.contains(&"a=ice-ufrag:uf"));
        assert!(l.contains(&"a=extmap:1 http:\\\\www.webrtc.org\\experiments\\rtp-hdrext\\abs-send-time"));
        assert!(l.contains(&"a=candidate:3 1 udp 16777215 52.112.172.93 58225 typ relay raddr 217.76.49.98 rport 40000"));
        assert!(!ngc.contains("tcptype") && l.contains(&"m=video 0 RTP/SAVP 39 40") && l.contains(&"m=x-data 0 RTP/SAVP 127 126"));
        // the answer side of our own offer, as the far end would read it
        let back = from_ngc(&ngc).expect("audio");
        assert_eq!(back.payload_types, [111, 9, 0]);
        assert_eq!(back.ssrc, Some(42));
    }

    #[test]
    fn an_answer_to_teams_desktop_has_the_streams_and_mids_of_its_offer() {
        let offered = from_ngc_offer(DESKTOP_OFFER).expect("audio");
        assert!(offered.sdp.contains("a=setup:actpass\r\n"), "no setup offered: either role");
        assert_eq!(offered.payload_types, [109, 102, 9, 0, 8, 101]);
        let answer = STANDARD_ANSWER;
        let ngc = to_ngc_answer(answer, &OfferExtras { ssrc: 7, cname: "x".into() }, DESKTOP_OFFER).expect("ngc");
        let l: Vec<&str> = ngc.split("\r\n").collect();
        let m: Vec<&&str> = l.iter().filter(|l| l.starts_with("m=")).collect();
        assert_eq!(m, [&"m=audio 50763 RTP/SAVP 102 9 0 8", &"m=video 0 RTP/SAVP 119 100"], "{ngc}");
        assert!(l.contains(&"a=group:BUNDLE audio_0") && l.contains(&"a=mid:audio_0") && l.contains(&"a=mid:video_1"));
        assert!(l.contains(&"a=label:main-video") && l.contains(&"a=setup:passive") && !l.contains(&"a=mid:0"));
        // an offer of Teams web keeps the declined streams of an audio-only Teams web client
        assert!(to_ngc(answer, &OfferExtras { ssrc: 7, cname: "x".into() }).expect("ngc").contains("a=group:BUNDLE 0\r\n"));
    }

    fn extras() -> OfferExtras {
        OfferExtras { ssrc: 7, cname: "x".into() }
    }

    /// The direction lines among `text`, in order.
    fn directions(text: &str) -> Vec<&str> {
        text.split("\r\n").filter(|l| ["a=sendrecv", "a=sendonly", "a=recvonly", "a=inactive"].contains(l)).collect()
    }

    /// The standard answer with `line` as its session level direction, ahead of the first m-line.
    fn answer_with_session_direction(line: &str) -> String {
        let a = STANDARD_ANSWER.replace("a=sendrecv\r\n", "").replace("a=fingerprint", &format!("{line}\r\na=fingerprint"));
        assert!(a.find(line) < a.find("m=audio"), "fixture: direction ahead of the first m-line");
        a
    }

    #[test]
    fn an_answer_keeps_the_direction_libwebrtc_chose() {
        for (chosen, offer_line, expect) in
            [("inactive", "a=inactive", "a=inactive"), ("recvonly", "a=sendonly", "a=recvonly"), ("sendonly", "a=recvonly", "a=sendonly"), ("sendrecv", "a=sendrecv", "a=sendrecv")]
        {
            let offer = DESKTOP_OFFER.replace("a=mid:audio_0\r\n", &format!("a=mid:audio_0\r\n{offer_line}\r\n"));
            let answer = STANDARD_ANSWER.replace("a=sendrecv\r\n", &format!("a={chosen}\r\n"));
            let ngc = to_ngc_answer(&answer, &extras(), &offer).expect("ngc");
            let (audio, video) = ngc.split_once("m=video").expect("declined video");
            assert_eq!(directions(audio), [expect], "{chosen}: audio direction");
            assert!(directions(video).is_empty(), "{chosen}: the declined section carries no direction");
            assert!(ngc.contains("a=mid:audio_0") && ngc.contains("a=mid:video_1") && ngc.contains("a=group:BUNDLE audio_0"), "{chosen}: mids");
        }
        let audio_of = |answer: &str| {
            let ngc = to_ngc_answer(answer, &extras(), DESKTOP_OFFER).expect("ngc");
            directions(ngc.split("m=video").next().unwrap_or("")).join(",")
        };
        let no_direction = STANDARD_ANSWER.replace("a=sendrecv\r\n", "");
        assert_eq!(audio_of(&no_direction), "a=sendrecv", "no direction at all");
        assert_eq!(audio_of(&answer_with_session_direction("a=inactive")), "a=inactive", "session level");
        let overridden = answer_with_session_direction("a=inactive").replace("a=setup:passive\r\n", "a=setup:passive\r\na=sendonly\r\n");
        assert_eq!(audio_of(&overridden), "a=sendonly", "the media level wins over the session level");
        let own = to_ngc(&answer_with_session_direction("a=inactive"), &extras()).expect("ngc");
        assert_eq!(directions(own.split("m=video").next().unwrap_or("")), ["a=sendrecv"], "our own offer keeps sendrecv");
    }

    #[test]
    fn successive_offers_carry_a_progressing_version_and_the_offered_direction() {
        let one = from_ngc_offer_at(DESKTOP_OFFER, 1).unwrap().sdp;
        let two = from_ngc_offer_at(&DESKTOP_OFFER.replace("a=mid:audio_0\r\n", "a=mid:audio_0\r\na=inactive\r\n"), 2).unwrap().sdp;
        assert!(one.contains("o=- 1 1 IN IP4 127.0.0.1\r\n") && two.contains("o=- 1 2 IN IP4 127.0.0.1\r\n"), "versions");
        assert!(directions(&two) == ["a=inactive"] && directions(&one) == ["a=sendrecv"], "media level and default");
        assert!(from_ngc_offer(DESKTOP_OFFER).unwrap().sdp == one, "from_ngc_offer is version 1");
        let session_level = DESKTOP_OFFER.replace("a=group:BUNDLE", "a=inactive\r\na=group:BUNDLE");
        assert!(directions(&from_ngc_offer_at(&session_level, 3).unwrap().sdp) == ["a=inactive"], "session level");
        let overridden = session_level.replace("a=mid:audio_0\r\n", "a=mid:audio_0\r\na=sendonly\r\n");
        assert!(directions(&from_ngc_offer_at(&overridden, 3).unwrap().sdp) == ["a=sendonly"], "the media level wins");
        assert!(from_ngc(ECHO_ANSWER).unwrap().sdp.contains("o=- 1 0 IN IP4 127.0.0.1\r\n"), "answers keep version 0");
        // the recorded offer is cut (its fingerprint is not whole) and stays convertible; a whole fingerprint passes as it is
        let whole = (0..32).map(|i| format!("{:02X}", i * 7)).collect::<Vec<_>>().join(":");
        let full = DESKTOP_OFFER.replace("B5:0F:53", &whole);
        assert!(full != DESKTOP_OFFER && !DESKTOP_OFFER.contains(&whole), "fixtures stay distinct");
        assert!(from_ngc_offer_at(&full, 1).unwrap().sdp.contains(&format!("a=fingerprint:sha-256 {whole}\r\n")), "whole fingerprint");
        assert!(one.contains("a=fingerprint:sha-256 B5:0F:53\r\n"), "cut fingerprint");
    }

    #[test]
    fn candidates_close_the_audio_section_and_leave_the_declined_ones_alone() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=sendrecv\r\nm=video 0 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\n";
        let host = "candidate:1 1 udp 2130706431 172.17.0.2 40000 typ host generation 0";
        let out = with_candidates(sdp, &[host.into(), "candidate:2 1 udp 1 abc.local 9 typ host".into()], true);
        assert!(out.contains(&format!("a={host}\r\n")) && !out.contains("abc.local"), "added, .local dropped");
        assert!(out.find("a=end-of-candidates").unwrap() < out.find("m=video").unwrap(), "closes the audio section");
        assert!(out.find(host).unwrap() < out.find("a=sendrecv").unwrap(), "no candidates: before the direction");
        assert!(out.ends_with("m=video 0 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\n"), "the declined section is untouched");
        assert!(!with_candidates(sdp, &[], false).contains("end-of-candidates"));
        assert!(with_candidates(&out, &[host.into()], true) == out, "again: no duplicate candidate or end marker");
        // existing candidates: after the last of them, and an existing end marker is not doubled
        let had = "m=audio 9 X 111\r\na=candidate:9 1 udp 1 10.0.0.1 9 typ host\r\na=candidate:8 1 udp 1 x.LOCAL 9 typ host\r\na=end-of-candidates\r\na=ssrc:1 cname:c\r\na=sendrecv\r\n";
        let out = with_candidates(had, &[format!("a={host}"), "x".into(), "candidate:3 1 udp 1 1.1.1.1 9 typ host\r\na=evil".into()], true);
        assert_eq!(out.matches("a=end-of-candidates").count(), 1, "one end marker");
        assert!(out.find("a=candidate:9").unwrap() < out.find(host).unwrap() && out.find(host).unwrap() < out.find("a=ssrc:1").unwrap(), "after the last one");
        assert!(!out.contains("x.LOCAL") && !out.contains("evil") && !out.contains("\r\nx\r\n"), "dropped");
        assert!(out.ends_with("a=sendrecv\r\na=end-of-candidates\r\n"), "the marker closes the section");
        let open = with_candidates("m=audio 9 X 111\r\na=sendrecv\r\n", &[host.into()], false);
        assert!(open.contains(host) && !open.contains("end-of-candidates"), "open section");
        assert!(with_candidates("m=audio 0 X 111\r\n", &[host.into()], true) == "m=audio 0 X 111\r\n", "a declined audio section gets none");
    }

    #[test]
    fn the_local_ssrc_is_the_first_one_with_a_cname() {
        assert_eq!(local_ssrc("m=audio 9 X 111\r\na=ssrc:42 cname:abc\r\na=ssrc:42 msid:s t\r\na=ssrc:43 cname:z\r\n"), Some((42, "abc".into())));
        assert_eq!(local_ssrc("m=audio 9 X 111\r\na=ssrc:42 msid:s t\r\na=ssrc:43 cname:z\u{e9}\r\n"), Some((43, "z\u{e9}".into())));
        for none in ["m=audio 9 X 111\r\n", "a=ssrc:42 cname:abc\r\n", "m=audio 9 X 1\r\na=ssrc:x cname:abc\r\n", "m=audio 9 X 1\r\na=ssrc:42 cname:\r\n", "m=audio 9 X 1\r\nm=video 9 X 2\r\na=ssrc:5 cname:v\r\n"] {
            assert_eq!(local_ssrc(none), None, "{}", none.len());
        }
    }

    #[test]
    fn the_answer_takes_the_dtls_server_role_in_the_audio_section_only() {
        let s = "m=audio 9 X 111\r\na=setup:active\r\nm=video 0 X 102\r\na=setup:active\r\n";
        let out = answer_as_dtls_server(s);
        assert_eq!(out.matches("a=setup:passive").count(), 1);
        assert!(out.ends_with("m=video 0 X 102\r\na=setup:active\r\n"), "the video section keeps its role");
        assert!(answer_as_dtls_server("m=audio 9 X 111\r\na=setup:passive\r\n").contains("a=setup:passive\r\n"));
        let kept = "m=audio 9 X 111\r\na=setup:actpass\r\nm=audio 0 X 111\r\na=setup:active\r\n";
        assert!(answer_as_dtls_server(kept) == kept, "actpass and a declined audio section stay");
        assert!(answer_as_dtls_server("m=audio 9 X 1\na=setup:active") == "m=audio 9 X 1\na=setup:passive", "line ends are kept");
    }

    #[test]
    fn a_hold_is_an_offer_with_every_live_line_inactive_and_a_video_line_is_declined() {
        let held = DESKTOP_OFFER.replace("a=mid:audio_0\r\n", "a=mid:audio_0\r\na=inactive\r\n").replace("a=recvonly", "a=inactive");
        assert_eq!((hold_of(&held), hold_of(DESKTOP_OFFER)), (Hold::Remote, Hold::Active));
        let audio_only_held = held.replace("m=video 3480", "m=video 0");
        assert_eq!(hold_of(&audio_only_held), Hold::Remote, "a declined line does not count");
        assert_eq!(hold_of(&held.replace("a=mid:audio_0\r\na=inactive", "a=mid:audio_0\r\na=sendrecv")), Hold::Active, "audio live again");
        assert_eq!(hold_of(&held.replace("a=mid:video_1\r\na=inactive", "a=mid:video_1\r\na=recvonly")), Hold::Active, "a live video line is not on hold");
        let receive_only = DESKTOP_OFFER.replace("a=mid:audio_0\r\n", "a=mid:audio_0\r\na=recvonly\r\n").replace("m=video 3480", "m=video 0");
        assert_eq!(hold_of(&receive_only), Hold::Active, "receive only is no hold");
        let session = DESKTOP_OFFER.replace("a=group:BUNDLE", "a=inactive\r\na=group:BUNDLE").replace("a=recvonly\r\n", "");
        assert_eq!(hold_of(&session), Hold::Remote, "session level");
        assert_eq!(hold_of(&session.replace("a=mid:audio_0\r\n", "a=mid:audio_0\r\na=sendrecv\r\n")), Hold::Active, "the media level wins");
        assert_eq!(hold_of(&format!("{held}m=x-data 3480 RTP/SAVP 127\r\na=sendrecv\r\n")), Hold::Remote, "a data line is not counted");
        assert_eq!(hold_of(&audio_only_held.replace("m=audio 3480", "m=audio 0")), Hold::Active, "nothing live is no hold");
        let offer = DESKTOP_OFFER.replace("a=recvonly", "a=sendrecv");
        let answer = to_ngc_answer(STANDARD_ANSWER, &extras(), &offer).expect("ngc");
        assert!(declines_every_other_line(&offer, &answer), "as answered");
        let altered = |from: &str, to: &str| answer.replace(from, to);
        for (label, bad) in [
            ("video port", altered("m=video 0 ", "m=video 3480 ")),
            ("video mid", altered("a=mid:video_1", "a=mid:video_9")),
            ("video label", altered("a=label:main-video", "a=label:other")),
            ("video line", altered("m=video 0 RTP/SAVP 119 100", "m=video 0 RTP/SAVP 119")),
            ("extra attribute", altered("a=label:main-video", "a=label:main-video\r\na=inactive")),
            ("audio mid", altered("a=mid:audio_0", "a=mid:0")),
            ("audio declined", altered("m=audio 50763 ", "m=audio 0 ")),
            ("section dropped", answer.split("m=video").next().unwrap().to_string()),
            ("section added", format!("{answer}m=video 0 RTP/SAVP 1\r\n")),
        ] {
            assert!(!declines_every_other_line(&offer, &bad), "{label}");
        }
        assert!(!declines_every_other_line(&offer.replace("m=audio 3480", "m=audio 0"), &answer), "an offer without live audio");
        let swapped = "m=video 0 RTP/SAVP 119 100\r\na=mid:video_1\r\na=label:main-video\r\n";
        let (head, rest) = answer.split_once("m=audio").unwrap();
        let audio = rest.split("m=video").next().unwrap();
        assert!(!declines_every_other_line(&offer, &format!("{head}{swapped}m=audio{audio}")), "order");
    }

    #[test]
    fn the_local_side_can_send_in_sendrecv_and_sendonly_answers_only() {
        for (dir, can) in [("sendrecv", true), ("sendonly", true), ("recvonly", false), ("inactive", false)] {
            let a = STANDARD_ANSWER.replace("a=sendrecv\r\n", &format!("a={dir}\r\n"));
            assert_eq!(local_can_send(&a), can, "{dir}");
            let session = answer_with_session_direction(&format!("a={dir}"));
            assert_eq!(local_can_send(&session), can, "{dir} at session level");
            let overridden = session.replace("a=setup:passive\r\n", "a=setup:passive\r\na=sendrecv\r\n");
            assert!(local_can_send(&overridden), "{dir} at session level, sendrecv on the media");
        }
        assert!(local_can_send(&STANDARD_ANSWER.replace("a=sendrecv\r\n", "")), "no direction is sendrecv");
        assert!(!local_can_send(""), "no audio section: nothing to send");
        assert!(!local_can_send("m=audio 0 UDP/TLS/RTP/SAVPF 0\r\na=sendrecv\r\n"), "declined audio");
        assert!(!local_can_send("m=video 9 X 96\r\na=sendrecv\r\n"), "video only");
        assert!(!local_can_send(&STANDARD_ANSWER.replace("m=audio 9", "m=audio 0")), "declined audio of a whole answer");
    }

    #[test]
    fn every_dialect_function_is_total() {
        let repeated = "m=audio 9 X 1\r\n".repeat(500);
        for junk in [
            "",
            "\u{0}\u{1}\u{2}",
            "v=0\r\nm=audio",
            "m=audio 0 RTP/SAVP 0\r\n",
            "a=ssrc:x cname:",
            &repeated,
            "m=",
            "m=audio",
            "m=audio 9",
            "a",
            "a=",
            "a=ssrc:",
            "a=candidate:",
            "\u{e9}\u{1f600}m=audio \u{fc}\r\na=\u{e9}:\u{e9}\r\n\u{e9}",
            "m=audio 9 X 1\r\na=candidate:\u{e9} \u{e9}\r\na=setup:active\r\na=ssrc:\u{e9} cname:\u{e9}\r\nm=",
        ] {
            let _ = (from_ngc_offer_at(junk, 1), from_ngc(junk), local_ssrc(junk), hold_of(junk), local_can_send(junk));
            let _ = (answer_as_dtls_server(junk), with_candidates(junk, &["x".into(), "candidate:\u{e9}".into()], true), to_ngc(junk, &extras()));
            let _ = (declines_every_other_line(junk, junk), to_ngc_answer(junk, &extras(), junk), with_candidates(junk, &[], false));
        }
        assert_eq!((hold_of(""), local_can_send(""), local_ssrc("")), (Hold::Active, false, None));
    }
}
