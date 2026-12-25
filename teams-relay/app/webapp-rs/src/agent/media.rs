//! The images of the messages of a light account (the part of src/agent/media.ts it uses): data/N/media, a file written
//! once and kept while a row names it. An image of AMS is fetched with the chatsvc token. The attachments of the slot of
//! a relay (data/N/files), with a SharePoint token of the same sign-in.

use super::http::{Http, send};
use super::token::Token;
use super::web::media::{MAX_DOWNLOAD, download_file, is_share_point_url};
use super::{Fail, text_of, warn};
use base64::Engine;
use sha1::Digest;
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Maximum size of an image fetched from a message.
const MAX_IMAGE: usize = 8_000_000;

/// The file extensions of the images, by content type, in the order the folder is looked in.
const MEDIA_EXT: [(&str, &str); 4] = [("image/png", "png"), ("image/jpeg", "jpg"), ("image/gif", "gif"), ("image/webp", "webp")];

/// sha1 hex, cut to 16: the names of the files of the media folder.
pub fn sha16(s: &str) -> String {
    sha1::Sha1::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

/// Image number `index` of message `mid`, without the extension.
pub fn image_key(chat: &str, mid: &str, index: usize) -> String {
    sha16(&format!("{chat}|{mid}|{index}"))
}

/// The 1x1 GIF Teams draws while it loads an image.
pub fn is_placeholder_image(d: &[u8]) -> bool {
    d.len() >= 10 && &d[..4] == b"GIF8" && u16::from_le_bytes([d[6], d[7]]) <= 1 && u16::from_le_bytes([d[8], d[9]]) <= 1
}

pub struct Media {
    dir: PathBuf,
    http: Http,
    /// addresses that could not be fetched, per image: no new attempt
    failed: RefCell<HashSet<String>>,
}

impl Media {
    pub fn new(dir: PathBuf, http: Http) -> Self {
        Media { dir, http, failed: RefCell::new(HashSet::new()) }
    }

    /// File of the image `key` of a message, already saved or fetched now from AMS with the chatsvc token; None when it
    /// cannot be read.
    pub async fn image(&self, key: &str, src: &str, token: &str) -> Option<String> {
        for (_, ext) in MEDIA_EXT {
            let file = self.dir.join(format!("{key}.{ext}"));
            let Ok(st) = std::fs::metadata(&file) else { continue };
            if st.len() > 1000 || !std::fs::read(&file).is_ok_and(|d| is_placeholder_image(&d)) {
                return Some(format!("{key}.{ext}"));
            }
            let _ = std::fs::remove_file(&file);
            super::info("media", "placeholder removed", &[("file", format!("{key}.{ext}").into())]);
        }
        let attempt = format!("{key} {src}");
        if src.is_empty() || self.failed.borrow().contains(&attempt) {
            return None;
        }
        // AMS, or its Teams gateway (asyncgw), which takes the same token
        let ams = regex::Regex::new(r"^https://[a-z0-9-]+\.(asm\.skype\.com|asyncgw\.teams\.microsoft\.com)/").expect("fixed");
        let mut got = None;
        if !token.is_empty() && ams.is_match(src) {
            match send(&self.http, "GET", src, vec![("Authorization", format!("Bearer {token}"))], vec![], 30_000).await {
                Ok(r) if r.ok() && r.body.len() <= MAX_IMAGE => {
                    let kind = r.header("content-type").unwrap_or("").split(';').next().unwrap_or("").trim().to_string();
                    got = Some((kind, r.body));
                }
                Ok(_) => {}
                Err(e) => warn("media", &text_of(&e), &[("src", super::cut(src, 60).into())]),
            }
        }
        let ext = got.as_ref().and_then(|(kind, _)| MEDIA_EXT.iter().find(|(t, _)| t == kind).map(|(_, e)| *e));
        let (Some((_, data)), Some(ext)) = (got, ext) else {
            self.failed.borrow_mut().insert(attempt);
            return None;
        };
        // still loading in Teams: the next read gets the image
        if is_placeholder_image(&data) {
            return None;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        std::fs::write(self.dir.join(format!("{key}.{ext}")), &data).ok()?;
        Some(format!("{key}.{ext}"))
    }

    /// A SharePoint or OneDrive attachment, by its address: the shares API of its site takes the address and answers with
    /// a link that carries its own short permission. File name in `files`, or why not.
    pub async fn download(&self, files: &Path, token: &Token, url: &str, name: &str) -> Result<String, &'static str> {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).filter(|_| is_share_point_url(url)).ok_or("not-sharepoint")?;
        let file = download_file(url, name);
        if files.join(&file).exists() {
            return Ok(file);
        }
        let access = token.access_token(&format!("https://{host}/.default")).await.map_err(|e| {
            warn("download", &text_of(&e), &[]);
            if matches!(e, Fail::SignedOut(_)) { "signed-out" } else { "unreachable" }
        })?;
        let share = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url);
        let mut at = format!("https://{host}/_api/v2.0/shares/u!{share}/driveItem/content");
        let mut headers = vec![("Authorization", format!("Bearer {access}"))];
        for _ in 0..5 {
            let r = send(&self.http, "GET", &at, std::mem::take(&mut headers), vec![], 300_000).await.map_err(|e| {
                warn("download", &text_of(&e), &[]);
                "unreachable"
            })?;
            match (r.status, r.header("location")) {
                (200, _) if r.body.len() > MAX_DOWNLOAD => return Err("too-large"),
                (200, _) => {
                    let _ = std::fs::create_dir_all(files);
                    return std::fs::write(files.join(&file), &r.body).map(|_| file).map_err(|_| "not-saved");
                }
                (300..400, Some(l)) => {
                    at = url::Url::parse(&at).and_then(|u| u.join(l)).map(String::from).ok().filter(|u| is_share_point_url(u)).ok_or("refused")?;
                }
                (status, _) => {
                    warn("download", "refused", &[("status", status.into())]);
                    return Err(if status == 404 { "not-found" } else { "refused" });
                }
            }
        }
        Err("refused")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attachment_comes_with_a_token_of_its_site_and_says_why_when_it_does_not() {
        use crate::agent::testing::{Net, response, run, temp_dir};
        let (net, dir) = (Net::new(), temp_dir());
        let file = dir.join("light-token.json");
        std::fs::write(&file, r#"{"refreshToken":"rt","clientId":"c","tenantId":"t","region":"emea","expiresOn":1}"#).expect("token");
        let token = Token::new(file, None, net.http());
        let media = Media::new(dir.join("media"), net.http());
        let files = dir.join("files");
        net.respond(|s| match s.url.as_str() {
            u if u.contains("/oauth2/v2.0/token") => response(200, &[], r#"{"access_token":"sp","expires_in":3600}"#),
            u if u.contains("/shares/") && s.header("authorization") == Some("Bearer sp") => {
                response(302, &[("Location", "/_layouts/15/download.aspx?tempauth=x")], "")
            }
            u if u.contains("download.aspx") && s.header("authorization").is_none() => response(200, &[], "hello"),
            _ => response(403, &[], ""),
        });
        let url = "https://contoso-my.sharepoint.com/personal/a/Documents/Report.PDF";
        let got = run(media.download(&files, &token, url, "Report.PDF")).expect("downloaded");
        assert_eq!((got.as_str(), std::fs::read(files.join(&got)).expect("file")), (download_file(url, "Report.PDF").as_str(), b"hello".to_vec()));
        let asked = net.requests();
        assert!(asked[0].text().contains("scope=https%3A%2F%2Fcontoso-my.sharepoint.com%2F.default"), "{}", asked[0].text());
        assert!(asked[1].url.starts_with("https://contoso-my.sharepoint.com/_api/v2.0/shares/u!aHR0cHM6"), "{}", asked[1].url);
        // saved once
        run(media.download(&files, &token, url, "Report.PDF")).expect("saved");
        assert_eq!(net.requests().len(), 3);

        // a redirect away from SharePoint is not followed, another site is never asked
        net.respond(|s| if s.url.contains("/shares/") { response(302, &[("Location", "https://evil.example/x")], "") } else { response(200, &[], "{}") });
        assert_eq!(run(media.download(&files, &token, "https://contoso-my.sharepoint.com/b", "b.txt")), Err("refused"));
        net.respond(|_| response(404, &[], ""));
        assert_eq!(run(media.download(&files, &token, "https://contoso-my.sharepoint.com/c", "c.txt")), Err("not-found"));
        assert_eq!(run(media.download(&files, &token, "https://contoso.example/x", "x")), Err("not-sharepoint"));
    }

    #[test]
    fn names_and_placeholders() {
        assert_eq!(sha16("a"), "86f7e437faa5a7fc");
        assert!(is_placeholder_image(b"GIF89a\x01\x00\x01\x00rest"));
        assert!(!is_placeholder_image(b"GIF89a\x10\x00\x01\x00rest"));
    }
}
