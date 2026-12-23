//! Crash-safe Maildir operations. Filenames use `<date>.<hash16>.thurn,U=<uid>`, with a
//! `:2,<flags>` suffix in cur/. External clients can change flags without losing the
//! UID.

use std::collections::VecDeque;
use crate::platform::{filesystem, permissions};
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SEEN: u8 = 1;
pub const ANSWERED: u8 = 2;
pub const FLAGGED: u8 = 4;
pub const DELETED: u8 = 8;
pub const DRAFT: u8 = 16;
pub const FORWARDED: u8 = 32;

pub(crate) const MAILDIR_BITS: u8 = DRAFT | FLAGGED | FORWARDED | ANSWERED | SEEN | DELETED;

/// Maildir requires flags in alphabetical order.
const LETTERS: [(char, u8); 6] = [('D', DRAFT), ('F', FLAGGED), ('P', FORWARDED), ('R', ANSWERED), ('S', SEEN), ('T', DELETED)];

#[test]
fn maildir_bits_match_letters() {
    assert_eq!(MAILDIR_BITS, LETTERS.iter().fold(0, |bits, (_, bit)| bits | bit));
}

pub(crate) const FLAGS: &str = if cfg!(windows) { "!2," } else { ":2," };

/// The base name survives moves between new/ and cur/ and changes to the flag suffix.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub sub: &'static str,
    pub base: String,
    pub info: String,
    // Keep the exact suffix when opening an existing file from another OS.
    pub(crate) suffix: &'static str,
}

impl Entry {
    pub(crate) fn from_rel(file: &str) -> Self {
        let (sub, name) = file.split_once('/').unwrap_or(("cur", file));
        Self::parse(if sub == "new" { "new" } else { "cur" }, name)
    }

    pub fn parse(sub: &'static str, name: &str) -> Self {
        for suffix in [":2,", "!2,"] {
            if let Some((base, info)) = name.rsplit_once(suffix)
                && !base.is_empty()
                && (suffix == ":2," || info.bytes().all(|b| b.is_ascii_alphabetic()))
            {
                return Self { sub, base: base.to_owned(), info: info.to_owned(), suffix };
            }
        }
        Self { sub, base: name.to_owned(), info: String::new(), suffix: "" }
    }

    /// Resolve relative to the folder’s Maildir root.
    pub fn rel(&self) -> String {
        format!("{}/{}{}{}", self.sub, self.base, self.suffix, self.info)
    }

    pub fn flags(&self) -> u8 {
        LETTERS.iter().filter(|(c, _)| self.info.contains(*c)).fold(0, |a, (_, f)| a | f)
    }

    /// The original digest prefix survives an index rebuild, unlike the
    /// full checksum recomputed when relinking an existing file.
    pub(crate) fn download_checksum(&self) -> Option<&str> {
        let (prefix, _) = self.base.split_once(OWN_MARKER)?;
        let (date, hash) = prefix.split_once('.')?;
        date.parse::<i64>().ok()?;
        (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
    }

    /// Read the server UID embedded at download time.
    pub fn uid(&self) -> Option<u32> {
        let rest = &self.base[self.base.find(",U=")? + 3..];
        rest.split(',').next()?.parse().ok()
    }

    /// Preserve other clients’ flag letters and leave untouched messages in new/.
    pub fn with_flags(&self, flags: u8) -> Self {
        let mut letters: Vec<char> = self.info.chars().filter(|c| !LETTERS.iter().any(|(l, _)| l == c)).collect();
        letters.extend(LETTERS.iter().filter(|(_, f)| flags & f != 0).map(|(c, _)| *c));
        letters.sort_unstable();
        let info: String = letters.into_iter().collect();
        let sub = if self.sub == "new" && info.is_empty() { "new" } else { "cur" };
        Self { sub, base: self.base.clone(), info, suffix: if sub == "new" { "" } else { FLAGS } }
    }

    /// Embed the assigned server UID in the existing filename.
    pub fn with_uid(&self, uid: u32) -> Self {
        let base = match self.base.find(",U=") {
            Some(i) => {
                let tail = &self.base[i + 3..];
                let after = tail.find(',').map(|j| &tail[j..]).unwrap_or("");
                format!("{},U={uid}{after}", &self.base[..i])
            }
            None => format!("{},U={uid}", self.base),
        };
        Self { base, suffix: if self.suffix.is_empty() { "" } else { FLAGS }, ..self.clone() }
    }
}

/// Generate the base filename for a downloaded message.
pub fn new_entry(date: i64, sha: &str, uid: u32, flags: u8) -> Entry {
    let e = Entry { sub: "new", suffix: "", base: format!("{date}.{}.thurn,U={uid}", &sha[..16]), info: String::new() };
    e.with_flags(flags)
}

pub(crate) const OWN_MARKER: &str = ".thurn,U=";

pub fn is_own_file(e: &Entry) -> bool {
    e.base.contains(OWN_MARKER)
}

/// A missing directory can mean an unmounted volume. Only an intact folder can establish deletion.
pub fn intact(dir: &Path) -> bool {
    ["cur", "new"].iter().all(|s| dir.join(s).is_dir())
}

/// Missing directories yield an empty listing. Check `intact` before propagating deletions.
pub fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for sub in ["cur", "new"] {
        let rd = match fs::read_dir(dir.join(sub)) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for ent in rd {
            let ent = ent?;
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') {
                continue;
            }
            out.push(Entry::parse(sub, name));
        }
    }
    Ok(out)
}

/// Only cache timestamps old enough that a later rename cannot share the same
/// filesystem clock tick. A recent directory gets one more scan after it settles.
pub(crate) fn mtime_cache_cutoff() -> i64 {
    (jiff::Timestamp::now().as_nanosecond() - 2_000_000_000)
        .try_into()
        .unwrap_or(0)
}

/// A change to either half of a Maildir invalidates a scan, even if the
/// other half has a newer mtime or a directory was replaced at the same path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot([Directory; 2]);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Directory {
    id: filesystem::FileId,
    mtime: i64,
    ctime: (i64, i64),
}

impl Snapshot {
    pub(crate) fn read(dir: &Path) -> Option<Self> {
        let read = |sub: &str| {
            let path = dir.join(sub);
            let m = fs::metadata(&path).ok()?;
            let (id, ctime) = filesystem::inspect(&path, &m).ok()?;
            m.is_dir().then(|| Directory {
                id,
                mtime: filesystem::modified_ns(&m),
                ctime,
            })
        };
        Some(Self([read("cur")?, read("new")?]))
    }

    pub(crate) fn mtime(self) -> i64 {
        self.0[0].mtime.max(self.0[1].mtime)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn same_dirs(self, other: Self) -> bool {
        self.0.iter().zip(other.0).all(|(a,b)| a.id == b.id)
    }
}

/// Use the newer directory timestamp to detect membership and flag renames between scans.
pub fn mtime(dir: &Path) -> i64 {
    ["cur", "new"]
        .iter()
        .filter_map(|s| fs::metadata(dir.join(s)).ok()?.modified().ok())
        .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .max()
        .unwrap_or(0)
}

pub fn create(dir: &Path) -> std::io::Result<()> {
    for sub in ["cur", "new", "tmp"] {
        permissions::private_dir().recursive(true).create(dir.join(sub))?;
    }
    Ok(())
}

/// Flush once per batch to avoid per-message disk waits. On read, a digest mismatch triggers a
/// fresh download.
pub fn flush(dir: &Path) -> std::io::Result<()> {
    filesystem::flush_batch(dir)
}

// FSEvents can report a write, metadata change and unpaired rename for the
// same download. A later edit or replacement at that path must still wake sync.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    id: filesystem::FileId,
    size: u64,
    pub(crate) modified: i64,
}

#[cfg(target_os = "macos")]
impl FileStamp {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() { return None; }
        Some(Self {
            id: filesystem::inspect(path, &meta).ok()?.0,
            size: meta.len(),
            modified: filesystem::modified_ns(&meta),
        })
    }
}

struct Download {
    at: Instant,
    dest: PathBuf,
    #[cfg(target_os = "macos")]
    stamp: Option<FileStamp>,
}

// The watcher can see both a rename-to and a paired rename for one download.
// A late or evicted notification safely falls back to normal reconciliation.
static DOWNLOADS: Mutex<VecDeque<Download>> = Mutex::new(VecDeque::new());

fn recent_downloads() -> std::sync::MutexGuard<'static, VecDeque<Download>> {
    let mut recent = DOWNLOADS.lock().unwrap_or_else(|e| e.into_inner());
    while recent.front().is_some_and(|d| d.at.elapsed() > Duration::from_secs(5)) {
        recent.pop_front();
    }
    recent
}

/// Register the destination before publication. Local deliveries awaiting upload
/// use deliver() directly and must wake the account.
pub(crate) fn deliver_download(dir: &Path, e: &Entry, raw: &[u8], link_from: Option<&Path>) -> std::io::Result<PathBuf> {
    let dest = dir.join(e.rel());
    deliver_with(&dest, dir, raw, link_from, |_source| {
        #[cfg(target_os = "macos")]
        let stamp = FileStamp::read(_source);
        let mut recent = recent_downloads();
        if recent.len() >= 1024 { recent.pop_front(); }
        recent.push_back(Download {
            at: Instant::now(),
            dest: dest.clone(),
            #[cfg(target_os = "macos")]
            stamp,
        });
    }).inspect_err(|_| recent_downloads().retain(|d| d.dest != dest))?;
    Ok(dest)
}

pub(crate) fn just_downloaded(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let stamp = recent_downloads().iter().rev().find(|d| d.dest == path).and_then(|d| d.stamp);
        stamp.is_some() && stamp == FileStamp::read(path)
    }
    #[cfg(not(target_os = "macos"))]
    recent_downloads().iter().rev().any(|d| d.dest == path)
}

/// Stage bytes in tmp/ before publishing the complete file. An identical source can be hard-linked.
/// Call `flush` after the batch for durability.
pub fn deliver(dir: &Path, e: &Entry, raw: &[u8], link_from: Option<&Path>) -> std::io::Result<PathBuf> {
    let dest = dir.join(e.rel());
    deliver_with(&dest, dir, raw, link_from, |_| {})?;
    Ok(dest)
}

fn deliver_with(dest: &Path, dir: &Path, raw: &[u8], link_from: Option<&Path>, before_publish: impl Fn(&Path)) -> std::io::Result<()> {
    if let Some(src) = link_from && permissions::can_link_private(src) {
        before_publish(src);
        if fs::hard_link(src, dest).is_ok() { return Ok(()); }
    }
    // Never reuse a temporary inode left by an older writer. It could
    // have broader permissions or another link outside the cache.
    #[cfg(windows)]
    permissions::check_path(&dir.join("tmp"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir.join("tmp"))?;
    file.write_all(raw)?;
    before_publish(file.path());
    #[cfg(windows)]
    {
        file.as_file().sync_all()?;
        filesystem::move_file(&file.into_temp_path(), dest, true)?;
    }
    #[cfg(unix)]
    file.persist(dest)?;
    Ok(())
}

pub fn rename(dir: &Path, from: &Entry, to: &Entry) -> std::io::Result<()> {
    if from == to {
        return Ok(());
    }
    fs::rename(dir.join(from.rel()), dir.join(to.rel()))
}

/// Escape reserved Maildir names and leading dots so clients recognize the path as a folder.
pub(crate) fn windows_reserved(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|prefix| stem.strip_prefix(prefix)
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n)))
}

#[cfg(any(windows, test))]
pub(crate) fn windows_component(s: &str, collision: bool) -> String {
    use sha2::{Digest, Sha256};
    let mut name: String = s.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    if name.is_empty() || name.starts_with('.') || windows_reserved(&name)
        || matches!(name.to_ascii_lowercase().as_str(), "cur" | "new" | "tmp") {
        name.insert(0, '_');
    }
    if collision || name != s || name.len() > 220 {
        name.truncate(name.floor_char_boundary(220));
        let hash: String = Sha256::digest(s.as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect();
        name.push('~');
        name.push_str(&hash);
    }
    name
}

#[cfg(windows)]
fn clean(s: &str) -> String { windows_component(s, false) }

#[cfg(unix)]
fn clean(s: &str) -> String {
    let s: String = s.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    match s.as_str() {
        "" | "." | ".." | "cur" | "new" | "tmp" => format!("{s}_"),
        _ if s.starts_with('.') => format!("_{s}"),
        _ => s,
    }
}

pub(crate) fn validate_name(leaf: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    anyhow::ensure!(!leaf.ends_with('.') && !windows_reserved(leaf) && !leaf.contains([':', '*', '?', '"', '<', '>', '|']),
        "Choose a valid Windows folder name");
    anyhow::ensure!(
        !leaf.is_empty() && leaf.trim() == leaf && leaf.len() <= 255
            && !leaf.contains(['/', '\\']) && !leaf.chars().any(char::is_control)
            && !matches!(leaf, "." | ".."),
        "Enter one folder name without slashes or leading or trailing spaces."
    );
    Ok(())
}

/// Directory relative to the mail root, containing one Maildir per server folder.
pub fn account_dir(account: &str) -> PathBuf {
    PathBuf::from(clean(account))
}

pub fn folder_dir(account: &str, name: &str, delim: Option<&str>) -> PathBuf {
    let mut p = account_dir(account);
    match delim.filter(|d| !d.is_empty()) {
        Some(d) => name.split(d).for_each(|part| p.push(clean(part))),
        None => p.push(clean(name)),
    }
    p
}

#[cfg(test)]
pub(crate) fn fixture_name(path: &str) -> String {
    path.replace(":2,", FLAGS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_from_rel_round_trip() {
        for sub in ["new", "cur"] {
            for name in ["msg", "msg:2,", "msg:2,FS", "msg!2,S"] {
                let entry = Entry::parse(sub, name);
                assert_eq!(Entry::from_rel(&entry.rel()), entry);
            }
        }
    }

    #[test]
    fn windows_names_are_distinct_and_bounded() {
        let cases = ["CON.txt", "Lpt1", "A?B", "A*B", "folder.", "folder ", "..", "dir:stream", "tmp", "TMP"];
        let mut seen = std::collections::HashSet::new();
        for name in cases {
            let mapped = windows_component(name, false);
            assert_ne!(mapped, name);
            assert!(!windows_reserved(&mapped));
            assert!(seen.insert(mapped.to_lowercase()));
        }
        assert_ne!(windows_component("Sales", false).to_lowercase(), windows_component("sales", true));
        assert!(windows_component(&"界".repeat(300), false).len() <= 255);
    }

    #[test]
    fn mixed_suffixes_keep_existing_paths() {
        for sep in [":2,", "!2,"] {
            let name = format!("msg!2,part,U=32{sep}Sx");
            let entry = Entry::parse("cur", &name);
            assert_eq!(entry.uid(), Some(32));
            assert_eq!(entry.rel(), format!("cur/{name}"));
            assert_eq!(entry.with_flags(FLAGGED).rel(), format!("cur/msg!2,part,U=32{FLAGS}Fx"));
        }
        assert_eq!(Entry::parse("cur", "a!2,test.pdf").base, "a!2,test.pdf");
    }

    #[test]
    fn names_roundtrip() {
        let e = Entry::parse("cur", "1700000000.abcdef0123456789.thurn,U=42:2,FSx");
        assert_eq!(e.uid(), Some(42));
        assert_eq!(e.flags(), FLAGGED | SEEN);
        // A flag edit by another client must preserve the base name and unknown flag letters.
        let e2 = e.with_flags(SEEN | ANSWERED);
        assert_eq!(e2.rel(), crate::maildir::fixture_name("cur/1700000000.abcdef0123456789.thurn,U=42:2,RSx"));
        let n = Entry::parse("new", "123.R1.host");
        assert_eq!(n.uid(), None);
        assert_eq!(n.with_flags(0).rel(), "new/123.R1.host");
        assert_eq!(n.with_flags(SEEN).rel(), crate::maildir::fixture_name("cur/123.R1.host:2,S"));
        assert_eq!(n.with_uid(7).base, "123.R1.host,U=7");
        assert_eq!(e.with_uid(9).base, "1700000000.abcdef0123456789.thurn,U=9");
    }

    #[test]
    fn folder_dirs_are_safe() {
        for key in ["older/account", ".hidden", "cur", "17489138-70dd-4920-99e1-ffcc97759950"] {
            assert_eq!(account_dir(key).join("INBOX"), folder_dir(key, "INBOX", None));
        }
        #[cfg(unix)]
        assert_eq!(account_dir("older/account"), PathBuf::from("older_account"));
        assert_eq!(folder_dir("a", "lists/proofs", Some("/")), PathBuf::from("a/lists/proofs"));
        #[cfg(unix)]
        assert_eq!(folder_dir("a", "x.cur", Some(".")), PathBuf::from("a/x/cur_"));
        #[cfg(unix)]
        assert_eq!(folder_dir("a", "../evil", None), PathBuf::from("a/_.._evil"));
        #[cfg(unix)]
        assert_eq!(folder_dir("a", ".hidden/x", Some("/")), PathBuf::from("a/_.hidden/x"));
    }
}
