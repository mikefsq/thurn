//! Crash-safe Maildir operations. Filenames use `<date>.<hash16>.thurn,U=<uid>`, with a
//! `:2,<flags>` suffix in cur/. External clients can change flags without losing the
//! UID.

use crate::store::{ANSWERED, DELETED, DRAFT, FLAGGED, FORWARDED, SEEN};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Maildir requires flags in alphabetical order.
const LETTERS: [(char, u8); 6] = [('D', DRAFT), ('F', FLAGGED), ('P', FORWARDED), ('R', ANSWERED), ('S', SEEN), ('T', DELETED)];

/// The base name survives moves between new/ and cur/ and changes to the flag suffix.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub sub: &'static str,
    pub base: String,
    pub info: String,
}

impl Entry {
    pub fn parse(sub: &'static str, name: &str) -> Self {
        let (base, info) = match name.rsplit_once(":2,") {
            Some((b, i)) => (b.to_string(), i.to_string()),
            None => (name.to_string(), String::new()),
        };
        Self { sub, base, info }
    }

    /// Resolve relative to the folder’s Maildir root.
    pub fn rel(&self) -> String {
        if self.sub == "new" && self.info.is_empty() {
            format!("new/{}", self.base)
        } else {
            format!("{}/{}:2,{}", self.sub, self.base, self.info)
        }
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
        Self { sub, base: self.base.clone(), info }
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
        Self { base, ..self.clone() }
    }
}

/// Generate the base filename for a downloaded message.
pub fn new_entry(date: i64, sha: &str, uid: u32, flags: u8) -> Entry {
    let e = Entry { sub: "new", base: format!("{date}.{}.thurn,U={uid}", &sha[..16]), info: String::new() };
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
    dev: u64,
    ino: u64,
    mtime: i64,
    ctime: (i64, i64),
}

impl Snapshot {
    pub(crate) fn read(dir: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let read = |sub: &str| {
            let m = fs::metadata(dir.join(sub)).ok()?;
            m.is_dir().then(|| Directory {
                dev: m.dev(), ino: m.ino(),
                mtime: m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
                ctime: (m.ctime(), m.ctime_nsec()),
            })
        };
        Some(Self([read("cur")?, read("new")?]))
    }

    pub(crate) fn mtime(self) -> i64 {
        self.0[0].mtime.max(self.0[1].mtime)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn same_dirs(self, other: Self) -> bool {
        self.0.iter().zip(other.0).all(|(a,b)| (a.dev, a.ino) == (b.dev, b.ino))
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
        fs::create_dir_all(dir.join(sub))?;
    }
    Ok(())
}

/// Flush once per batch to avoid per-message disk waits. On read, a digest mismatch triggers a
/// fresh download.
pub fn flush(dir: &Path) -> std::io::Result<()> {
    let f = File::open(dir)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    f.sync_all()
}

// The watcher can see both a rename-to and a paired rename for one download.
// A late or evicted notification safely falls back to normal reconciliation.
static DOWNLOADS: Mutex<VecDeque<(Instant, PathBuf)>> = Mutex::new(VecDeque::new());

fn recent_downloads() -> std::sync::MutexGuard<'static, VecDeque<(Instant, PathBuf)>> {
    let mut recent = DOWNLOADS.lock().unwrap_or_else(|e| e.into_inner());
    while recent.front().is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(5)) {
        recent.pop_front();
    }
    recent
}

/// Register the destination before publication. Local deliveries awaiting upload
/// use deliver() directly and must wake the account.
pub(crate) fn deliver_download(dir: &Path, e: &Entry, raw: &[u8], link_from: Option<&Path>) -> std::io::Result<PathBuf> {
    let dest = dir.join(e.rel());
    {
        let mut recent = recent_downloads();
        if recent.len() >= 1024 { recent.pop_front(); }
        recent.push_back((Instant::now(), dest.clone()));
    }
    deliver(dir, e, raw, link_from).inspect_err(|_| {
        recent_downloads().retain(|(_, path)| *path != dest);
    })
}

pub(crate) fn just_downloaded(path: &Path) -> bool {
    recent_downloads().iter().rev().any(|(_, dest)| dest == path)
}

/// Stage bytes in tmp/ before publishing the complete file. An identical source can be hard-linked.
/// Call `flush` after the batch for durability.
pub fn deliver(dir: &Path, e: &Entry, raw: &[u8], link_from: Option<&Path>) -> std::io::Result<PathBuf> {
    let dest = dir.join(e.rel());
    if let Some(src) = link_from
        && fs::hard_link(src, &dest).is_ok()
    {
        return Ok(dest);
    }
    let tmp = dir.join("tmp").join(&e.base);
    File::create(&tmp)?.write_all(raw)?;
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

pub fn rename(dir: &Path, from: &Entry, to: &Entry) -> std::io::Result<()> {
    if from == to {
        return Ok(());
    }
    fs::rename(dir.join(from.rel()), dir.join(to.rel()))
}

/// Escape reserved Maildir names and leading dots so clients recognize the path as a folder.
fn clean(s: &str) -> String {
    let s: String = s.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    match s.as_str() {
        "" | "." | ".." | "cur" | "new" | "tmp" => format!("{s}_"),
        _ if s.starts_with('.') => format!("_{s}"),
        _ => s,
    }
}

pub(crate) fn validate_name(leaf: &str) -> anyhow::Result<()> {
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
mod tests {
    use super::*;

    #[test]
    fn names_roundtrip() {
        let e = Entry::parse("cur", "1700000000.abcdef0123456789.thurn,U=42:2,FSx");
        assert_eq!(e.uid(), Some(42));
        assert_eq!(e.flags(), FLAGGED | SEEN);
        // A flag edit by another client must preserve the base name and unknown flag letters.
        let e2 = e.with_flags(SEEN | ANSWERED);
        assert_eq!(e2.rel(), "cur/1700000000.abcdef0123456789.thurn,U=42:2,RSx");
        let n = Entry::parse("new", "123.R1.host");
        assert_eq!(n.uid(), None);
        assert_eq!(n.with_flags(0).rel(), "new/123.R1.host");
        assert_eq!(n.with_flags(SEEN).rel(), "cur/123.R1.host:2,S");
        assert_eq!(n.with_uid(7).base, "123.R1.host,U=7");
        assert_eq!(e.with_uid(9).base, "1700000000.abcdef0123456789.thurn,U=9");
    }

    #[test]
    fn folder_dirs_are_safe() {
        for key in ["older/account", ".hidden", "cur", "17489138-70dd-4920-99e1-ffcc97759950"] {
            assert_eq!(account_dir(key).join("INBOX"), folder_dir(key, "INBOX", None));
        }
        assert_eq!(account_dir("older/account"), PathBuf::from("older_account"));
        assert_eq!(folder_dir("a", "lists/proofs", Some("/")), PathBuf::from("a/lists/proofs"));
        assert_eq!(folder_dir("a", "x.cur", Some(".")), PathBuf::from("a/x/cur_"));
        assert_eq!(folder_dir("a", "../evil", None), PathBuf::from("a/_.._evil"));
        assert_eq!(folder_dir("a", ".hidden/x", Some("/")), PathBuf::from("a/_.hidden/x"));
    }
}
