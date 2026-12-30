//! List, save, and open message attachments.

use anyhow::{Context, Result};
use mail_parser::MessageParser;
use thurn_render::mime::{self, contents};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

pub mod executable;
pub use executable::{Restriction, open_restriction, save_only};
use crate::platform::quarantine::mark_from_mail;

pub const SAVE_ONLY: &str = Restriction::LaunchFormat.explain();

pub fn list_parsed(msg: &mail_parser::Message, raw: &[u8]) -> Vec<Attachment> {
    let mut out: Vec<Attachment> = mime::attachments(msg)
        .enumerate()
        .filter(|(_, a)| !a.is_content_type("message", "external-body"))
        .map(|(index, a)| {
            let content_type = part_type(&a);
            Attachment { index, name: file_name(a.attachment_name(), &content_type), content_type, size: contents(&a).len(), on_server: false }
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

/// Remove path components, leading dots, and characters that reorder or hide text from
/// sender-supplied names.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = crate::visible_text(base).chars().map(|c| if c.is_control() || ":*?\"<>|".contains(c) { '_' } else { c }).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    let mut s = if cleaned.is_empty() { "attachment".to_string() } else { cleaned };
    if s.len() > MAX_NAME {
        // Keep extension: desktop needs it to pick an app, open checks need it to refuse one.
        let ext = s.rfind('.').filter(|&dot| dot > 0 && s.len() - dot <= 32).map(|dot| s.split_off(dot)).unwrap_or_default();
        while s.len() + ext.len() > MAX_NAME {
            s.pop();
        }
        s.push_str(&ext);
    }
    crate::platform::filesystem::portable_name(s)
}

/// In bytes. File systems stop at 255. Leaves room for a "-1" suffix.
const MAX_NAME: usize = 200;

/// Choose an unused filename if another attachment already exists in the directory.
pub fn save(raw: &[u8], index: usize, dir: &Path) -> Result<PathBuf> {
    write_copy(raw, index, dir, false)
}

fn write_copy(raw: &[u8], index: usize, dir: &Path, for_desktop: bool) -> Result<PathBuf> {
    let msg = MessageParser::default().parse(raw).context("cannot parse message")?;
    let part = mime::attachments(&msg).nth(index).filter(|p| !p.is_content_type("message", "external-body")).context("attachment unavailable")?;
    let content_type = part_type(&part);
    let name = file_name(part.attachment_name(), &content_type);
    let data = contents(&part);
    if for_desktop && let Some(reason) = open_restriction(part.attachment_name().unwrap_or(""), &name, &content_type, &data) {
        anyhow::bail!("{}", reason.explain());
    }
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
    let mut f = crate::platform::permissions::private_file().create_new(true).open(&path)?;
    let written = std::io::Write::write_all(&mut f, &data);
    drop(f);
    if let Err(e) = written {
        // Full disk: never leave half an attachment under the real name.
        let _ = std::fs::remove_file(&path);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    let _ = mark_from_mail(&path);
    Ok(path)
}

/// Use the attachment numbering from `list` to retrieve decoded bytes.
pub fn bytes(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let msg = MessageParser::default().parse(raw)?;
    let part = mime::attachments(&msg).nth(index).filter(|p| !p.is_content_type("message", "external-body"))?;
    Some(contents(&part).into_owned())
}

/// Write to the exact destination chosen in Save As.
pub fn save_as(raw: &[u8], index: usize, path: &Path) -> Result<Option<&'static str>> {
    let data = bytes(raw, index).context("no such attachment")?;
    crate::platform::filesystem::replace_private(path, &data).with_context(|| format!("writing {}", path.display()))?;
    Ok(mark_from_mail(path))
}

pub fn download_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(Path::to_path_buf).or_else(|| Some(u.home_dir().to_path_buf())))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Open a private temporary copy in the desktop’s default application.
pub fn open(raw: &[u8], index: usize, tmp_root: &Path) -> Result<PathBuf> {
    desktop_copy(raw, index, tmp_root, Some(&open_path))
}

/// Drag targets can launch files just like the desktop opener.
pub fn drag(raw: &[u8], index: usize, tmp_root: &Path) -> Result<PathBuf> {
    desktop_copy(raw, index, tmp_root, None)
}

type Launcher<'a> = &'a dyn Fn(&Path) -> Result<()>;

fn desktop_copy(raw: &[u8], index: usize, tmp_root: &Path, launch: Option<Launcher<'_>>) -> Result<PathBuf> {
    std::fs::create_dir_all(tmp_root)?;
    let dir = crate::platform::permissions::temp_dir(tmp_root, if launch.is_some() { "open-" } else { "drag-" })?;
    let path = write_copy(raw, index, dir.path(), true)?;
    if let Some(launch) = launch { launch(&path)?; }
    // The desktop handler may still be starting when the launcher exits.
    let _ = dir.keep();
    Ok(path)
}

/// Delete attachment copies made for other programs more than `age` ago. Runs at launch: no
/// program reports when it is done with its copy. Keeps folders with a file saved later, that
/// can be user's work.
pub fn remove_old_copies(tmp_root: &Path, age: Duration) {
    for entry in std::fs::read_dir(tmp_root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        // file_type does not follow links.
        if ["open-", "drag-", "exchange-"].iter().any(|p| name.to_string_lossy().starts_with(p))
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && unused_since(&entry.path(), age).unwrap_or(false)
            && let Err(e) = std::fs::remove_dir_all(entry.path())
        {
            log::warn!("Could not remove an old attachment copy: {e}");
        }
    }
}

fn unused_since(dir: &Path, age: Duration) -> std::io::Result<bool> {
    let created = dir.metadata()?.created()?;
    if created.elapsed().unwrap_or_default() <= age { return Ok(false); }
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        // Finder writes .DS_Store on its own. Copy itself takes at most minutes.
        if file.file_name() != ".DS_Store" && file.metadata()?.modified()? > created + Duration::from_secs(600) { return Ok(false); }
    }
    Ok(true)
}

pub fn open_path(path: &Path) -> Result<()> {
    crate::platform::launch::open_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSG: &[u8] = b"From: a@x.org\r\nSubject: s\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nhi\r\n--B\r\nContent-Type: application/pdf; name=\"../../etc/report.pdf\"\r\nContent-Disposition: attachment; filename=\"../../etc/report.pdf\"\r\n\r\nPDFDATA\r\n--B--\r\n";

    #[test]
    fn attachment_names_stay_in_folder() -> Result<()> {
        for name in ["../x", "/etc/x", r"..\\x", "CON.txt", &"a".repeat(300)] {
            let dir = tempfile::tempdir()?;
            let raw = String::from_utf8_lossy(MSG).replace("../../etc/report.pdf", name);
            let file = &list(raw.as_bytes())[0].name;
            assert!(!file.is_empty() && file.len() <= 200 && !file.contains(['/', '\\']));
            #[cfg(windows)]
            assert!(!crate::maildir::windows_reserved(file));
            let saved = save(raw.as_bytes(), 0, dir.path())?;
            assert_eq!(saved, dir.path().join(file));
            assert_eq!(std::fs::read(saved)?, b"PDFDATA");
        }
        Ok(())
    }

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
        let dir = std::env::temp_dir().join(format!("thurn-att-parts-{}", crate::ids::random_hex(8).unwrap()));
        let saved = save(raw, pdf.index, &dir).unwrap();
        assert_eq!(saved, dir.join("report.pdf"));
        assert_eq!(std::fs::read(saved).unwrap(), b"PDFDATA");
        assert!(bytes(raw, 0).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn desktop_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let launched = std::cell::RefCell::new(Vec::new());
        let launch = |p: &Path| { launched.borrow_mut().push(p.to_owned()); Ok(()) };
        let msg = String::from_utf8_lossy(MSG);
        for raw in [msg.replace(".pdf", ".hta"), msg.replace("application/pdf","application/x-msdownload"),
                    msg.replace("PDFDATA", "MZ"), msg.replace(".pdf", ".command"), msg.replace(".pdf", ".lnk")] {
            assert!(desktop_copy(raw.as_bytes(), 0, dir.path(), Some(&launch)).is_err());
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        }
        assert!(launched.borrow().is_empty());
        for (i,ext) in ["pdf","png"].iter().enumerate() {
            let raw = msg.replace("report.pdf", &format!("report.{ext}"));
            let path = desktop_copy(raw.as_bytes(),0,dir.path(),Some(&launch)).unwrap();
            assert_eq!(path.extension().unwrap(), *ext);
            assert_eq!(launched.borrow()[i],path);
        }
        assert_eq!(launched.borrow().len(),2);
        save_as(msg.replace(".pdf",".exe").as_bytes(),0,&dir.path().join("a.exe")).unwrap();
    }

    #[test]
    fn disguised_script_is_save_only_and_never_inherits_execute_bits() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let raw = String::from_utf8_lossy(MSG).replace("PDFDATA", "#!/bin/sh");
        let dir = tempfile::tempdir().unwrap();
        let err = drag(raw.as_bytes(), 0, dir.path()).unwrap_err();
        assert_eq!(err.to_string(), SAVE_ONLY);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);

        let path = dir.path().join("existing");
        std::fs::write(&path, "old").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        save_as(raw.as_bytes(), 0, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh");
        #[cfg(unix)]
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o111, 0);
        let pdf = drag(MSG, 0, dir.path()).unwrap();
        assert_eq!(std::fs::read(pdf).unwrap(), b"PDFDATA");
    }

    #[test]
    fn long_names_keep_their_extension() {
        for stem in ["a".repeat(220), "報".repeat(70)] {
            let name = safe_name(&format!("{stem}.pdf"));
            assert!(name.ends_with(".pdf") && name.len() <= MAX_NAME, "{name}");
            assert_eq!(safe_name(&name), name);
        }
        // No real extension: plain cut.
        assert_eq!(safe_name(&format!("a.{}", "b".repeat(300))).len(), MAX_NAME);
    }

    #[test]
    fn old_copies_go_but_edited_ones_stay() -> Result<()> {
        let root = tempfile::tempdir()?;
        let day = Duration::from_secs(86400);
        let unused = drag(MSG, 0, root.path())?;
        let edited = drag(MSG, 0, root.path())?;
        std::fs::File::options().write(true).open(&edited)?.set_modified(std::time::SystemTime::now() + day)?;
        let other = root.path().join("view-1.html");
        std::fs::write(&other, "x")?;
        remove_old_copies(root.path(), day);
        assert!(unused.exists(), "too young");
        std::thread::sleep(Duration::from_millis(20));
        remove_old_copies(root.path(), Duration::ZERO);
        assert!(!unused.parent().unwrap().exists());
        assert!(edited.exists() && other.exists());
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn save_as_drops_old_streams() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("existing.pdf");
        let zone = dir.path().join("existing.pdf:Zone.Identifier");
        let extra = dir.path().join("existing.pdf:old");
        std::fs::write(&path, "old")?;
        std::fs::write(&zone, b"[ZoneTransfer]\r\nZoneId=0\r\n")?;
        std::fs::write(&extra, b"old data")?;
        assert_eq!(save_as(MSG, 0, &path).unwrap(), None);
        assert_eq!(std::fs::read(&path)?, b"PDFDATA");
        assert_eq!(std::fs::read(&zone)?, b"[ZoneTransfer]\r\nZoneId=3\r\n");
        assert_eq!(std::fs::read(&extra).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        Ok(())
    }

    #[test]
    fn names_are_safe_and_saves_dont_overwrite() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\x07b?.txt"), "a_b_.txt");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name("invoice\u{202E}fdp.html"), "invoicefdp.html");
        assert_eq!(safe_name("\u{200B}.\u{2066}bashrc"), "bashrc");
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
