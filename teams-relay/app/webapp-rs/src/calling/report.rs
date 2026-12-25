//! The report of one call: what the worker saw of it, step by step, written once when the call ends to
//! `<state>/call-reports/<since>-<in|out>.json` (mode 0600), the newest `KEPT` kept. Nothing in it is a token, a link or an
//! SDP body: the callers pass bounded categories and numbers, and a detail is cut at 200 characters.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Reports kept in the directory, the newest by their `since`.
pub const KEPT: usize = 30;
/// Characters of a step detail and of the end reason.
const DETAIL: usize = 200;
/// Longest peer MRI taken as one.
const PEER: usize = 128;
const DIR: &str = "call-reports";

/// The steps of one call, from its start.
pub struct Report {
    since: i64,
    direction: &'static str,
    peer: String,
    group: bool,
    video: bool,
    t0: Instant,
    steps: Vec<(u64, String, String)>,
    trouter_lost: u32,
}

fn cut(text: &str) -> String {
    text.chars().take(DETAIL).collect()
}

/// The peer when it reads as an MRI (`8:orgid:<guid>`), else "unknown": the field comes from a push.
fn mri(peer: &str) -> String {
    let fits = !peer.is_empty() && peer.len() <= PEER && peer.chars().all(|c| c.is_ascii_alphanumeric() || ":-_.@".contains(c));
    if fits { peer.to_string() } else { "unknown".into() }
}

/// `<since>-<in|out>.json` of a report: its `since` and name, None for any other file.
fn owned(name: &str) -> Option<(u64, &str)> {
    let stem = name.strip_suffix(".json")?;
    let (since, direction) = stem.split_once('-')?;
    if !matches!(direction, "in" | "out") || since.is_empty() || since.len() > 19 || !since.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((since.parse().ok()?, name))
}

fn create_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.recursive(true).create(dir)
}

/// Removes the reports beyond the newest `KEPT`; a file that is not a report of this worker is never touched.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut reports: Vec<(u64, String)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            owned(&name).map(|(since, name)| (since, name.to_string()))
        })
        .collect();
    reports.sort();
    let excess = reports.len().saturating_sub(KEPT);
    for (_, name) in reports.into_iter().take(excess) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

impl Report {
    pub fn new(since: i64, direction: &'static str, peer: &str, group: bool, video: bool) -> Report {
        Report { since, direction, peer: mri(peer), group, video, t0: Instant::now(), steps: vec![], trouter_lost: 0 }
    }

    /// A step now; the detail is cut at 200 characters.
    pub fn step(&mut self, name: &str, detail: &str) {
        self.steps.push((self.t0.elapsed().as_millis() as u64, name.to_string(), cut(detail)));
    }

    /// A Trouter connection lost while the call was on.
    pub fn lost(&mut self) {
        self.trouter_lost += 1;
    }

    /// Writes the report and prunes the old ones; the path of the new file.
    pub fn finish(&self, state_dir: &Path, end: &str, answered: bool, media: Value) -> std::io::Result<PathBuf> {
        let dir = state_dir.join(DIR);
        create_dir(&dir)?;
        let path = dir.join(format!("{}-{}.json", self.since, self.direction));
        let body = json!({
            "since": self.since,
            "direction": self.direction,
            "peer": self.peer,
            "group": self.group,
            "video": self.video,
            "steps": self.steps,
            "trouterLost": self.trouter_lost,
            "answered": answered,
            "end": cut(end),
            "media": media,
        });
        crate::agent::write_private(&path, body.to_string().as_bytes())?;
        crate::agent::chmod_private(&path)?;
        prune(&dir);
        Ok(path)
    }
}

#[cfg(test)]
impl Report {
    /// The steps recorded so far, as `(ms, name, detail)`.
    pub(super) fn steps(&self) -> &[(u64, String, String)] {
        &self.steps
    }

    /// Whether a step `name` with exactly `detail` was recorded.
    pub(super) fn has_step(&self, name: &str, detail: &str) -> bool {
        self.steps.iter().any(|s| s.1 == name && s.2 == detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).expect("report")).expect("json")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir.join(DIR)).expect("dir").map(|e| e.expect("entry").file_name().into_string().expect("utf8")).collect();
        n.sort();
        n
    }

    #[test]
    fn a_report_is_written_private_with_its_fields() {
        let dir = crate::agent::testing::temp_dir();
        let mut r = Report::new(1_700_000_000_000, "in", "8:orgid:abc", true, false);
        r.step("ring", "");
        r.lost();
        let path = r.finish(&dir, "callEnd", true, json!({ "codec": "opus" })).expect("written");
        assert!(path.ends_with("call-reports/1700000000000-in.json"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let v = read(&path);
        assert_eq!(
            (v["direction"].clone(), v["group"].clone(), v["trouterLost"].clone(), v["end"].clone()),
            (json!("in"), json!(true), json!(1), json!("callEnd"))
        );
        assert_eq!(v["steps"][0][1], "ring");
        assert_eq!(v["media"]["codec"], "opus");
        assert_eq!(
            (v["since"].clone(), v["peer"].clone(), v["video"].clone(), v["answered"].clone()),
            (json!(1_700_000_000_000i64), json!("8:orgid:abc"), json!(false), json!(true))
        );
        assert!(v["steps"][0][0].is_u64());
    }

    #[test]
    fn the_directory_is_created_private_and_a_report_over_a_wider_file_becomes_private() {
        let dir = crate::agent::testing::temp_dir().join("missing").join("state");
        let r = Report::new(5, "out", "8:orgid:abc", false, true);
        let path = r.finish(&dir, "hangup", false, Value::Null).expect("written in a new directory");
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        r.finish(&dir, "hangup", false, Value::Null).expect("written again");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read(&path)["media"], Value::Null);
    }

    #[test]
    fn a_state_directory_that_cannot_hold_the_reports_is_an_error_and_not_a_panic() {
        let dir = crate::agent::testing::temp_dir();
        let file = dir.join("not-a-directory");
        std::fs::write(&file, b"x").unwrap();
        let r = Report::new(1, "in", "8:orgid:abc", false, false);
        assert!(r.finish(&file, "callEnd", false, Value::Null).is_err());
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(blocked.join(DIR).join("1-in.json")).unwrap();
        assert!(r.finish(&blocked, "callEnd", false, Value::Null).is_err());
    }

    #[test]
    fn only_the_newest_30_reports_stay() {
        let dir = crate::agent::testing::temp_dir();
        let reports = dir.join(DIR);
        std::fs::create_dir_all(&reports).unwrap();
        for n in 0..=30u64 {
            std::fs::write(reports.join(format!("{}-in.json", 1_000_000_000_000 + n)), b"{}").unwrap();
        }
        let path = Report::new(2_000_000_000_000, "in", "8:orgid:abc", false, false).finish(&dir, "callEnd", false, Value::Null).expect("written");
        assert_eq!(names(&dir).len(), KEPT);
        assert!(!reports.join("1000000000000-in.json").exists());
        assert!(!reports.join("1000000000001-in.json").exists());
        assert!(reports.join("1000000000002-in.json").exists());
        assert!(path.exists());
    }

    #[test]
    fn retention_leaves_every_file_that_is_not_a_report_of_the_worker() {
        let dir = crate::agent::testing::temp_dir();
        let reports = dir.join(DIR);
        std::fs::create_dir_all(&reports).unwrap();
        let others = ["notes.json", "1-in.json.bak", "abc-in.json", "5-sideways.json", "-in.json", "7-out.json.tmp", "README"];
        for name in others {
            std::fs::write(reports.join(name), b"keep").unwrap();
        }
        std::fs::create_dir(reports.join("3-in.json")).unwrap();
        for n in 0..40u64 {
            std::fs::write(reports.join(format!("{}-out.json", 1_000 + n)), b"{}").unwrap();
        }
        Report::new(9_000, "in", "8:orgid:abc", false, false).finish(&dir, "callEnd", false, Value::Null).expect("written");
        let left = names(&dir);
        for name in others {
            assert!(left.iter().any(|n| n == name), "{name} removed");
        }
        assert!(reports.join("3-in.json").is_dir());
        let owned_left = left.iter().filter(|n| owned(n).is_some() && !reports.join(n).is_dir()).count();
        assert_eq!(owned_left, KEPT);
        assert!(!reports.join("1000-out.json").exists());
        assert!(reports.join("9000-in.json").exists());
    }

    #[test]
    fn a_detail_is_cut_at_200_characters() {
        let dir = crate::agent::testing::temp_dir();
        let mut r = Report::new(1, "out", "8:orgid:abc", false, false);
        r.step("end", &"x".repeat(500));
        let path = r.finish(&dir, &"y".repeat(500), false, Value::Null).expect("written");
        let v = read(&path);
        assert_eq!(v["steps"][0][2].as_str().unwrap().chars().count(), 200);
        assert_eq!(v["end"].as_str().unwrap().chars().count(), 200);
    }

    #[test]
    fn a_cut_never_splits_a_character_and_utf8_is_written_as_it_is() {
        let dir = crate::agent::testing::temp_dir();
        let mut r = Report::new(1, "out", "8:orgid:abc", false, false);
        let text = "è€😀".repeat(100);
        r.step("end", &text);
        let path = r.finish(&dir, "più", false, Value::Null).expect("written");
        let v = read(&path);
        let detail = v["steps"][0][2].as_str().unwrap();
        assert_eq!(detail.chars().count(), 200);
        assert_eq!(detail, text.chars().take(200).collect::<String>());
        assert_eq!(v["end"], "più");
        assert!(std::str::from_utf8(&std::fs::read(&path).unwrap()).is_ok());
    }

    #[test]
    fn a_peer_that_is_not_an_mri_is_not_written() {
        for bad in ["", "8:orgid:abc https://x/y?token=1", "line\nbreak", &"a".repeat(129)] {
            assert_eq!(Report::new(1, "in", bad, false, false).peer, "unknown");
        }
        assert_eq!(Report::new(1, "in", "8:orgid:0a1b2c3d-0000-4000-8000-123456789abc", false, false).peer, "8:orgid:0a1b2c3d-0000-4000-8000-123456789abc");
    }

    #[test]
    fn a_long_call_keeps_every_step_and_each_detail_stays_cut() {
        let dir = crate::agent::testing::temp_dir();
        let mut r = Report::new(1, "in", "8:orgid:abc", false, false);
        for n in 0..2_000 {
            r.step("keepalive", &format!("{n}{}", "x".repeat(300)));
        }
        let v = read(&r.finish(&dir, "callEnd", true, Value::Null).unwrap());
        let steps = v["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2_000);
        assert!(steps.iter().all(|s| s[2].as_str().unwrap().chars().count() == 200));
        assert!(steps[1_999][2].as_str().unwrap().starts_with("1999x"));
    }

    #[test]
    fn a_report_names_a_step_per_call_in_order_with_growing_times() {
        let dir = crate::agent::testing::temp_dir();
        let mut r = Report::new(1, "in", "8:orgid:abc", false, false);
        r.step("ring", "");
        r.step("attached", "");
        r.step("end", "callEnd");
        let v = read(&r.finish(&dir, "callEnd", false, Value::Null).unwrap());
        let steps = v["steps"].as_array().unwrap();
        assert_eq!(steps.iter().map(|s| s[1].as_str().unwrap()).collect::<Vec<_>>(), ["ring", "attached", "end"]);
        assert!(steps.windows(2).all(|w| w[0][0].as_u64() <= w[1][0].as_u64()));
    }
}
