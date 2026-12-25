//! Images the app sends, into data/N/uploads where the agent reads them (src/lib/uploads.ts), and the files the agent
//! wrote, served (src/lib/files.ts).

use crate::web::{Error, Res, Resp, err};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Body, Frame};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const MAX_UPLOAD: usize = 10_000_000;
/// What a file of any size leaves free on the disk.
pub const FREE_FLOOR: u64 = 5_000_000_000;
pub const NO_ROOM: &str = "The server does not have room for this file: it keeps 5 GB of its disk free.";
const KEEP_MS: u128 = 86_400_000;

pub fn uploads_dir(slot: i64) -> PathBuf {
    crate::slotdb::slot_dir(slot).join("uploads")
}

/// The type of an image from its first bytes.
pub fn image_ext(head: &[u8]) -> Option<&'static str> {
    let at = |i: usize, b: &[u8]| head.get(i..i + b.len()) == Some(b);
    if at(0, &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("png");
    }
    if at(0, &[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    if at(0, &[0x47, 0x49, 0x46, 0x38]) {
        return Some("gif");
    }
    if at(0, &[0x52, 0x49, 0x46, 0x46]) && at(8, &[0x57, 0x45, 0x42, 0x50]) {
        return Some("webp");
    }
    None
}

pub fn image_type(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "gif" => "image/gif",
        _ => "image/webp",
    }
}

/// An image, written to data/N/uploads; uploads older than a day go. Returns the file name.
pub fn save_image(slot: i64, data: &[u8]) -> Res<String> {
    if data.is_empty() {
        return Err(err(400, "Missing image"));
    }
    if data.len() > MAX_UPLOAD {
        return Err(err(413, "Image larger than 10 MB"));
    }
    let Some(ext) = image_ext(data) else {
        return Err(err(415, "Only PNG, JPEG, GIF or WebP images can be sent inline: send other files as files"));
    };
    store(slot, ext, data)
}

/// A file of the MCP, written to data/N/uploads as `<16 hex>.bin` for a `sendfile`; pruned like the images. Returns the file name.
pub fn save_file(slot: i64, data: &[u8]) -> Res<String> {
    if data.is_empty() {
        return Err(err(400, "Missing file"));
    }
    if data.len() > MAX_UPLOAD {
        return Err(err(413, "File larger than 10 MB"));
    }
    store(slot, "bin", data)
}

/// Bytes free on the disk of `dir`, None when the system does not say.
#[cfg(unix)]
pub fn free_space(dir: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str())).ok()?;
    // SAFETY: statvfs is plain data, filled by the call from a NUL terminated path
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(path.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}

/// The web app, which asks, runs on Linux only.
#[cfg(windows)]
pub fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// Whether `more` bytes can be written and the disk still keeps FREE_FLOOR.
pub fn has_room(free: Option<u64>, more: u64) -> bool {
    free.is_none_or(|f| f.saturating_sub(more) >= FREE_FLOOR)
}

/// data/N/uploads, made when missing, without the files older than a day.
fn prepared(slot: i64) -> Res<PathBuf> {
    let dir = uploads_dir(slot);
    std::fs::create_dir_all(&dir)?;
    let now = std::time::SystemTime::now();
    for e in std::fs::read_dir(&dir)?.flatten() {
        let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| now.duration_since(t).ok()).is_some_and(|d| d.as_millis() > KEEP_MS);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(dir)
}

fn new_name(ext: &str) -> String {
    format!("{}.{ext}", crate::auth::crypto::hex(&crate::auth::crypto::random(8)))
}

fn store(slot: i64, ext: &str, data: &[u8]) -> Res<String> {
    let dir = prepared(slot)?;
    let name = new_name(ext);
    std::fs::write(dir.join(&name), data)?;
    Ok(name)
}

/// Removes the file of an upload that did not finish, also when the request is dropped.
pub(crate) struct Part(pub(crate) PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A file from the page of any size, written to data/N/uploads as `<16 hex>.bin` while its body arrives, never whole
/// in memory. `declared` is its Content-Length, 0 without one. Returns the file name.
pub async fn save_stream<B>(slot: i64, mut body: B, declared: u64, free: impl Fn(&Path) -> Option<u64>) -> Res<String>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let dir = prepared(slot)?;
    if !has_room(free(&dir), declared) {
        return Err(err(413, NO_ROOM));
    }
    let name = new_name("bin");
    let part = Part(dir.join(format!("{name}.part")));
    let mut f = tokio::fs::File::create(&part.0).await?;
    let mut size = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| Error::Internal(format!("upload: {e}")))?;
        let Some(chunk) = frame.data_ref() else { continue };
        if !has_room(free(&dir), chunk.len() as u64) {
            return Err(err(413, NO_ROOM));
        }
        size += chunk.len() as u64;
        f.write_all(chunk).await?;
    }
    f.flush().await?;
    if size == 0 {
        return Err(err(400, "Missing file"));
    }
    std::fs::rename(&part.0, dir.join(&name))?;
    Ok(name)
}

/// A file the agent wrote, with its headers, read as it is sent; 404 when it is not there.
pub fn file_response(file: &Path, headers: &[(&str, String)]) -> Res<Resp> {
    file_response_from(file, None, headers)
}

/// The same, from the byte a `Range: bytes=N-` names on: the rest of a file whose connection was cut. No other range is
/// taken: the whole file answers it.
pub fn file_response_from(file: &Path, range: Option<&str>, headers: &[(&str, String)]) -> Res<Resp> {
    let open = std::fs::File::open(file).and_then(|f| Ok((f.metadata()?, f)));
    let Some((meta, mut f)) = open.ok().filter(|(m, _)| m.is_file()) else { return Err(err(404, "Not found")) };
    let from = range.and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<u64>().ok());
    if from.is_some_and(|n| n >= meta.len()) {
        return Err(err(416, "Nothing left of this file"));
    }
    let at = from.unwrap_or(0);
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(at))?;
    let mut b = hyper::Response::builder()
        .status(if from.is_some() { 206 } else { 200 })
        .header("content-length", (meta.len() - at).to_string())
        .header("x-content-type-options", "nosniff");
    if from.is_some() {
        b = b.header("content-range", format!("bytes {at}-{}/{}", meta.len() - 1, meta.len()));
    }
    for (k, v) in headers {
        b = b.header(*k, v.as_str());
    }
    let chunks = futures_util::stream::unfold(tokio::fs::File::from_std(f), |mut f| async move {
        let mut buf = vec![0; 256 * 1024];
        // a read that fails ends the body short of its length, which the browser reports as a failed download
        let n = f.read(&mut buf).await.ok().filter(|n| *n > 0)?;
        buf.truncate(n);
        Some((Ok::<_, Infallible>(Frame::data(Bytes::from(buf))), f))
    });
    Ok(b.body(StreamBody::new(chunks).boxed_unsync()).expect("response"))
}

pub fn attachment_name(name: Option<&str>) -> String {
    let re = regex::Regex::new(r#"[\\/:*?"<>|\r\n]+"#).expect("fixed");
    let clean = re.replace_all(name.unwrap_or(""), "_").into_owned();
    use crate::agent::files::drive::{cut, split, units};
    let (stem, ext) = split(&clean);
    let shown = format!("{}{ext}", cut(stem, 150 - units(ext)));
    if shown.is_empty() { "file".into() } else { shown }
}

/// Every UTF-16 unit outside printable ASCII, and the quote, as "_".
pub fn content_disposition(name: &str) -> String {
    let ascii: String = name.encode_utf16().map(|u| if (0x20..=0x7e).contains(&u) && u != u16::from(b'"') { char::from(u as u8) } else { '_' }).collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", crate::js::encode_uri_component(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(attachment_name(Some("a/b:c?.pdf")), "a_b_c_.pdf");
        assert_eq!(attachment_name(None), "file");
        assert_eq!(attachment_name(Some("ré sumé (1).pdf")), "ré sumé (1).pdf");
        assert_eq!(content_disposition("café \"x\".pdf"), "attachment; filename=\"caf_ _x_.pdf\"; filename*=UTF-8''caf%C3%A9%20%22x%22.pdf");
        assert_eq!(image_ext(b"GIF89a"), Some("gif"));
    }

    #[test]
    fn a_file_that_is_no_image_is_refused_as_an_inline_image_and_points_to_files() {
        let Err(crate::web::Error::Http(status, detail, _)) = save_image(7, b"%PDF-1.7") else { panic!("accepted") };
        assert_eq!(status, 415);
        assert_eq!(detail, "Only PNG, JPEG, GIF or WebP images can be sent inline: send other files as files");
    }

    fn body(chunks: &[&'static [u8]]) -> impl Body<Data = Bytes, Error = std::io::Error> + Unpin {
        let frames: Vec<std::io::Result<Frame<Bytes>>> = chunks.iter().map(|c| Ok(Frame::data(Bytes::from_static(c)))).collect();
        StreamBody::new(futures_util::stream::iter(frames))
    }

    #[tokio::test]
    async fn a_streamed_upload_is_staged_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("tr-uploads-{}", std::process::id()));
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let before = std::env::var_os("APP_DB");
        // SAFETY: the tests that set the environment hold TEST_ENV
        unsafe { std::env::set_var("APP_DB", dir.join("app.db")) };
        let plenty = |_: &Path| Some(FREE_FLOOR + 1_000);
        let left = || std::fs::read_dir(uploads_dir(3)).unwrap().count();

        let name = save_stream(3, body(&[b"abc", b"def"]), 6, plenty).await.unwrap();
        assert!(crate::agent::files::is_upload(&name), "{name}");
        assert_eq!(std::fs::read(uploads_dir(3).join(&name)).unwrap(), b"abcdef");

        let refused = |r: Res<String>| match r {
            Err(Error::Http(status, detail, _)) => (status, detail),
            other => panic!("{other:?}"),
        };
        // the declared length alone would take the disk under its floor
        assert_eq!(refused(save_stream(3, body(&[b"abc"]), 1_001, plenty).await), (413, NO_ROOM.to_string()));
        // no length declared and the disk fills while the body arrives
        let full = |_: &Path| Some(FREE_FLOOR + 2);
        assert_eq!(refused(save_stream(3, body(&[b"ab", b"cde"]), 0, full).await), (413, NO_ROOM.to_string()));
        assert_eq!(refused(save_stream(3, body(&[]), 0, plenty).await), (400, "Missing file".to_string()));
        assert_eq!(left(), 1, "a refusal leaves no part of a file");

        let response = file_response(&uploads_dir(3).join(&name), &[("content-type", "text/plain".into())]).unwrap();
        assert_eq!(response.headers()["content-length"], "6");
        assert_eq!(response.into_body().collect().await.unwrap().to_bytes().as_ref(), b"abcdef");
        assert!(matches!(file_response(&uploads_dir(3), &[]), Err(Error::Http(404, _, _))), "a folder is no file");
        let part = |range: &'static str| file_response_from(&uploads_dir(3).join(&name), Some(range), &[]);
        let rest = part("bytes=4-").unwrap();
        assert_eq!((rest.status().as_u16(), rest.headers()["content-range"].to_str().unwrap()), (206, "bytes 4-5/6"));
        assert_eq!(rest.into_body().collect().await.unwrap().to_bytes().as_ref(), b"ef");
        assert!(matches!(part("bytes=6-"), Err(Error::Http(416, _, _))));
        for whole in ["bytes=1-2", "bytes=-2", "lines=1-"] {
            assert_eq!(part(whole).unwrap().status().as_u16(), 200, "{whole}");
        }

        // SAFETY: as above
        unsafe {
            match before {
                Some(v) => std::env::set_var("APP_DB", v),
                None => std::env::remove_var("APP_DB"),
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_over_150_units_keeps_its_extension_and_never_splits_a_pair() {
        let units = |s: &str| s.encode_utf16().count();
        let long = format!("{}.pdf", "a".repeat(250));
        let cut = attachment_name(Some(&long));
        assert_eq!((units(&cut), cut.ends_with(".pdf")), (150, true));
        assert_eq!(cut, format!("{}.pdf", "a".repeat(146)));

        // 146 units are left for the stem: the 73rd emoji would be the 147th
        let wide = format!("x{}.pdf", "\u{1F600}".repeat(100));
        let cut = attachment_name(Some(&wide));
        assert_eq!(cut, format!("x{}.pdf", "\u{1F600}".repeat(72)));
        assert!(!cut.contains('\u{FFFD}') && units(&cut) <= 150);

        assert_eq!(attachment_name(Some(&"b".repeat(255))), "b".repeat(150));
        let wide_plain = "\u{1F600}".repeat(100);
        let cut = attachment_name(Some(&wide_plain));
        assert_eq!(cut, "\u{1F600}".repeat(75));
        let no_ext = format!("{}.{}", "c".repeat(100), "e".repeat(100));
        assert_eq!(attachment_name(Some(&no_ext)), format!("{}.", "c".repeat(100)) + &"e".repeat(49), "a tail of 100 units is no extension");
        let exact = format!("{}.pdf", "d".repeat(146));
        assert_eq!(attachment_name(Some(&exact)), exact);
    }
}
