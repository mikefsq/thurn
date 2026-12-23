//! Save and print messages. Every call blocks. Run it on a worker.
use crate::{Paths, mailbox::bulk::BATCH, store::Store};
use anyhow::Context as _;
use std::{collections::HashMap, path::Path, sync::Arc};

/// A file name from a subject, without its extension.
pub fn file_name(subject: &str) -> String {
    let n: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
    if n.trim().is_empty() { "message".to_string() } else { n.trim().to_string() }
}

/// Save each original as EML in `dir`.
pub fn save_all(paths: &Paths, ids: &[i64], dir: &Path) -> anyhow::Result<()> {
    let mut suffixes = HashMap::new();
    let store = Store::open_reader(paths)?;
    for batch in ids.chunks(BATCH) {
        for row in store.selected_rows(batch)? {
            let raw = store.load_complete_body(row.id)?.context("Message unavailable")?;
            export_eml(dir, &file_name(&row.subject), &raw, &mut suffixes)?;
        }
    }
    Ok(())
}

/// Copy the originals to a new private directory, for a drag to another program.
pub fn for_drag(paths: &Paths, ids: &[i64]) -> anyhow::Result<Vec<std::path::PathBuf>> {
    const UNAVAILABLE: &str = "Download complete messages before exporting them.";
    let store = Store::open_reader(paths)?;
    let dir = paths.tmp().join(format!("drag-{}", thurn_base::ids::random_hex(12)?));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(&dir)?;
    let mut suffixes = HashMap::new();
    let result = ids.iter().map(|&id| {
        let row = store.row(id)?.context(UNAVAILABLE)?;
        let raw = store.load_complete_body(id)?.context(UNAVAILABLE)?;
        let name = row.subject.trim();
        let base = crate::attachments::safe_name(if name.is_empty() { "message" } else { name });
        Ok(export_eml(&dir, &base, &raw, &mut suffixes)?)
    }).collect::<anyhow::Result<Vec<_>>>();
    if result.is_err() { let _ = std::fs::remove_dir_all(dir); }
    result
}

/// Printable text of each message, and whether encrypted ones were left out.
/// `file` is the content of a message opened outside the store.
pub fn pages(paths: &Paths, ids: &[i64], file: Option<&Arc<Vec<u8>>>) -> anyhow::Result<(Vec<String>, bool)> {
    let store = Store::open_reader(paths)?;
    let mut pages = Vec::new();
    let mut skipped = false;
    for &id in ids {
        let raw = match file {
            Some(raw) => raw.clone(),
            None => Arc::new(store.load_complete_body(id)?.context("Message unavailable")?),
        };
        let o = crate::crypto::open_quiet(&raw);
        if o.report.locked || o.report.decrypt_error.is_some() {
            skipped = true;
            continue;
        }
        pages.push(print_message(o.display.as_deref().unwrap_or(&raw)));
    }
    Ok((pages, skipped))
}

/// Never overwrite another export or an existing file, even if subjects collide.
pub(crate) fn export_eml(dir: &std::path::Path, base: &str, raw: &[u8],
                         suffixes: &mut std::collections::HashMap<String, usize>) -> std::io::Result<std::path::PathBuf> {
    let n = suffixes.entry(base.to_owned()).or_default();
    loop {
        *n += 1;
        let path = dir.join(if *n == 1 { format!("{base}.eml") } else { format!("{base} ({n}).eml") });
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(e) = std::io::Write::write_all(&mut file, raw) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn print_message(raw: &[u8]) -> String {
    use thurn_render::address_list;
    let message = mail_parser::MessageParser::default().parse_headers(raw);
    let m = message.as_ref();
    let mut text = String::new();
    for (name, value) in [
        ("From", address_list(m.and_then(|m| m.from()))),
        ("To", address_list(m.and_then(|m| m.to()))),
        ("Cc", address_list(m.and_then(|m| m.cc()))),
        ("Date", m.and_then(|m| m.date()).map(|d| d.to_rfc822()).unwrap_or_default()),
        ("Subject", m.and_then(|m| m.subject()).unwrap_or("").to_string()),
    ] {
        if !value.is_empty() { text.push_str(&format!("{name}: {value}\n")); }
    }
    text.push('\n');
    text.push_str(&thurn_render::quotable_text(raw));
    text
}
