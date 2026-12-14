//! List, save, and open message attachments.

use anyhow::{Context, Result};
use mail_parser::{MessageParser, MimeHeaders};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Attachment {
    pub index: usize,
    pub name: String,
    pub content_type: String,
    pub size: usize,
    /// Fetch the complete message before reading a deferred attachment.
    pub on_server: bool,
}

/// Deferred parts follow locally available attachments in the displayed numbering.
pub fn list(raw: &[u8]) -> Vec<Attachment> {
    let mime = PreviewMime::for_index(raw);
    let Some(msg) = MessageParser::default().parse(mime.raw()) else { return vec![] };
    mime.attachments(&msg)
}

mod preview;
pub use preview::PreviewMime;

pub(crate) fn list_parsed(msg: &mail_parser::Message, raw: &[u8]) -> Vec<Attachment> {
    let mut out: Vec<Attachment> = msg
        .attachments()
        .enumerate()
        .filter(|(_, a)| !a.is_content_type("message", "external-body"))
        .map(|(index, a)| {
            let content_type = part_type(a);
            Attachment { index, name: file_name(a.attachment_name(), &content_type), content_type, size: a.contents().len(), on_server: false }
        })
        .collect();
    out.extend(crate::partial::omitted(raw).into_iter().map(|o| Attachment {
        index: usize::MAX,
        // Use the final download name so the attachment list can still identify an unnamed part
        // after download.
        name: display_name(&o.name, &o.content_type),
        content_type: o.content_type,
        size: o.size as usize,
        on_server: true,
    }));
    out
}

/// For unnamed parts, derive the display name from the MIME type.
pub fn display_name(name: &str, content_type: &str) -> String {
    file_name(Some(name), content_type)
}

fn part_type(part: &mail_parser::MessagePart<'_>) -> String {
    part.content_type()
        .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
        .unwrap_or_else(|| "application/octet-stream".into())
}

/// Use the same safe filename for listing and saving.
fn file_name(name: Option<&str>, content_type: &str) -> String {
    match name.filter(|n| !n.trim().is_empty()) {
        Some(n) => safe_name(n),
        None => {
            let ext = match content_type {
                "text/calendar" | "application/ics" => ".ics",
                "text/plain" => ".txt",
                "text/html" => ".html",
                "application/pdf" => ".pdf",
                "image/png" => ".png",
                "image/jpeg" => ".jpg",
                "message/rfc822" => ".eml",
                _ => "",
            };
            format!("attachment{ext}")
        }
    }
}

/// Remove path components and leading dots from sender-supplied names.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().map(|c| if c.is_control() || ":*?\"<>|".contains(c) { '_' } else { c }).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    let mut s = if cleaned.is_empty() { "attachment".to_string() } else { cleaned };
    while s.len() > 200 {
        s.pop();
    }
    s
}

/// Choose an unused filename if another attachment already exists in the directory.
pub fn save(raw: &[u8], index: usize, dir: &Path) -> Result<PathBuf> {
    let msg = MessageParser::default().parse(raw).context("cannot parse message")?;
    let part = msg.attachments().nth(index).filter(|p| !p.is_content_type("message", "external-body")).context("attachment unavailable")?;
    let name = file_name(part.attachment_name(), &part_type(part));
    std::fs::create_dir_all(dir)?;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    let mut path = dir.join(&name);
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}{ext}"));
        n += 1;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    std::io::Write::write_all(&mut f, part.contents())?;
    Ok(path)
}

/// Use the attachment numbering from `list` to retrieve decoded bytes.
pub fn bytes(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let msg = MessageParser::default().parse(raw)?;
    Some(msg.attachments().nth(index).filter(|p| !p.is_content_type("message", "external-body"))?.contents().to_vec())
}

/// Write to the exact destination chosen in Save As.
pub fn save_as(raw: &[u8], index: usize, path: &Path) -> Result<()> {
    let data = bytes(raw, index).context("no such attachment")?;
    std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))
}

pub fn download_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(Path::to_path_buf).or_else(|| Some(u.home_dir().to_path_buf())))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Open a private temporary copy in the desktop’s default application.
pub fn open(raw: &[u8], index: usize, tmp_root: &Path) -> Result<PathBuf> {
    let dir = tmp_root.join(format!("open-{}", crate::compose::random_hex(6)?));
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = save(raw, index, &dir)?;
    open_path(&path)?;
    Ok(path)
}

pub fn open_path(path: &Path) -> Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("starting {opener}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSG: &[u8] = b"From: a@x.org\r\nSubject: s\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nhi\r\n--B\r\nContent-Type: application/pdf; name=\"../../etc/report.pdf\"\r\nContent-Disposition: attachment; filename=\"../../etc/report.pdf\"\r\n\r\nPDFDATA\r\n--B--\r\n";

    #[test]
    fn an_unnamed_attachment_is_listed_under_one_name_before_and_after_its_download() {
        let on_server = b"Content-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: message/external-body; access-type=x-thurn; size=7\r\n\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment\r\n\r\n--B--\r\n";
        let downloaded = b"Content-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment\r\n\r\nPDFDATA\r\n--B--\r\n";
        let (before, after) = (list(on_server), list(downloaded));
        assert!(before.len() == 1 && before[0].on_server, "{before:?}");
        assert_eq!(before[0].name, "attachment.pdf");
        assert!(after.len() == 1 && !after[0].on_server, "{after:?}");
        assert_eq!(after[0].name, before[0].name);
    }

    #[test]
    fn placeholder_before_a_downloaded_part_keeps_its_name_and_bytes_together() {
        let raw = String::from_utf8_lossy(MSG).replace(
            "--B\r\nContent-Type: application/pdf",
            "--B\r\nContent-Type: message/external-body; access-type=x-thurn\r\nContent-Disposition: attachment\r\n\r\nContent-Type: image/png\r\n\r\n--B\r\nContent-Type: application/pdf",
        );
        let raw = raw.as_bytes();
        let pdf = list(raw).into_iter().find(|a| a.name == "report.pdf").unwrap();
        assert!(pdf.index > 0);
        let dir = std::env::temp_dir().join(format!("thurn-att-parts-{}", crate::compose::random_hex(8).unwrap()));
        let saved = save(raw, pdf.index, &dir).unwrap();
        assert_eq!(saved, dir.join("report.pdf"));
        assert_eq!(std::fs::read(saved).unwrap(), b"PDFDATA");
        assert!(bytes(raw, 0).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_are_safe_and_saves_dont_overwrite() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\x07b?.txt"), "a_b_.txt");
        assert_eq!(safe_name(""), "attachment");
        let l = list(MSG);
        assert_eq!((l.len(), l[0].name.as_str(), l[0].content_type.as_str()), (1, "report.pdf", "application/pdf"));
        let dir = std::env::temp_dir().join(format!("thurn-att-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p1 = save(MSG, 0, &dir).unwrap();
        let p2 = save(MSG, 0, &dir).unwrap();
        assert_eq!(p1, dir.join("report.pdf"));
        assert_eq!(p2, dir.join("report-1.pdf"));
        assert_eq!(std::fs::read(&p1).unwrap(), b"PDFDATA");
        let _ = std::fs::remove_dir_all(dir);
    }
}
