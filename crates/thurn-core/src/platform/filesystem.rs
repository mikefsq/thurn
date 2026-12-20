//! File identity and publication. Callers choose the durability boundary so a
//! sync batch need not pay for a flush after each message.
use std::{
    fs::{self, File, Metadata},
    io::{self, Write},
    path::Path,
};
use tempfile::NamedTempFile;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    pub volume: u64,
    pub node: u64,
    pub upper: u64,
}

pub(crate) fn file_id(path: &Path) -> io::Result<FileId> {
    inspect(path, &fs::metadata(path)?).map(|v| v.0)
}

pub(crate) fn existing_id(path: &Path) -> io::Result<Option<FileId>> {
    match file_id(path) {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Unix journals from schema 7 contain only an inode. Windows always needs
// both halves of FILE_ID_128 and the volume serial, even on an NTFS volume.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct RecordedId {
    pub inode: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Vec<u8>>,
}

impl RecordedId {
    pub fn capture(id: FileId) -> Self {
        #[cfg(unix)]
        return Self {
            inode: id.node,
            identity: None,
        };
        #[cfg(windows)]
        Self {
            inode: 0,
            identity: Some(id.windows_bytes()),
        }
    }
    pub fn matches(&self, id: FileId) -> bool {
        #[cfg(unix)]
        return self.identity.is_none() && self.inode != 0 && self.inode == id.node;
        #[cfg(windows)]
        {
            self.inode == 0 && self.identity.as_ref() == Some(&id.windows_bytes())
        }
    }
}

#[cfg(any(test, windows))]
impl FileId {
    fn windows_bytes(self) -> Vec<u8> {
        let mut bytes = b"WIN1".to_vec();
        for field in [self.volume, self.node, self.upper] {
            bytes.extend(field.to_le_bytes());
        }
        bytes
    }
}

/// A private, flushed file on the destination volume. The caller can still
/// choose between replacement, exclusive publication, and rollback.
pub(crate) fn stage(path: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    super::permissions::private_dir()
        .recursive(true)
        .create(dir)?;
    stage_in(dir, data)
}

fn stage_in(dir: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    stage_parts(dir, &[data])
}

fn stage_parts(dir: &Path, parts: &[&[u8]]) -> io::Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(dir)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.as_file().sync_all()?;
    Ok(file)
}

/// Atomically replace the directory entry. Callers managing a recovery
/// journal sync the parent separately before advancing its state.
pub(crate) fn replace_private(path: &Path, data: &[u8]) -> io::Result<()> {
    publish_replacement(stage(path, data)?, path)
}

/// The caller has already created a private directory.
pub(crate) fn replace_parts(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    publish_replacement(stage_parts(path.parent().ok_or(io::ErrorKind::InvalidInput)?, parts)?, path)
}

fn publish_replacement(file: NamedTempFile, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    file.persist(path)?;
    #[cfg(windows)]
    move_file(&file.into_temp_path(), path, true)?;
    Ok(())
}

/// Flush the contents before publication. Require an existing staging
/// directory so missing archive storage cannot be silently recreated.
pub(crate) fn publish_new(dir: &Path, path: &Path, data: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    stage_in(dir, data)?.persist_noclobber(path)?;
    #[cfg(windows)]
    rename_new(&stage_in(dir, data)?.into_temp_path(), path)?;
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) use std::os::unix::fs::symlink as test_link_dir;
#[cfg(all(test, windows))]
pub(crate) fn test_link_dir(target: &Path, link: &Path) -> io::Result<()> {
    // Junctions work on NTFS without developer mode.
    let status = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("creating test junction"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_directory(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(unix)]
    File::open(path)
}

use std::path::PathBuf;
/// A path as header text: printable ASCII stays, other bytes are %XX.
pub(crate) fn encode_path(p: &std::path::Path) -> String {
    #[cfg(windows)]
    if p.to_str().is_none() {
        use std::os::windows::ffi::OsStrExt;
        return format!("%W{}", p.as_os_str().encode_wide().map(|u| format!("{u:04X}")).collect::<String>());
    }
    p.as_os_str().as_encoded_bytes().iter().map(|&b| if b.is_ascii_graphic() && b != b'%' { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

pub(crate) fn decode_path(v: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = v.trim().strip_prefix("%W")
        && s.is_ascii() && s.len().is_multiple_of(4)
        && let Ok(units) = (0..s.len()).step_by(4).map(|i| u16::from_str_radix(&s[i..i+4], 16)).collect::<Result<Vec<_>, _>>()
    {
        use std::os::windows::ffi::OsStringExt;
        return PathBuf::from(std::ffi::OsString::from_wide(&units));
    }
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    let b = v.trim().as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(x)) => {
                out.push(x);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    #[cfg(windows)]
    return PathBuf::from(String::from_utf8_lossy(&out).as_ref());
    #[cfg(unix)]
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

pub(crate) fn portable_name(s: String) -> String {
    #[cfg(windows)]
    let s = {
        let mut s = s;
        s.truncate(s.trim_end_matches(['.', ' ']).len());
        if s.is_empty() || crate::maildir::windows_reserved(&s) { s.insert(0, '_'); }
        s
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_preserves_volume_and_high_bits() {
        let id = FileId {
            volume: 1,
            node: 2,
            upper: 3,
        };
        assert_ne!(
            id.windows_bytes(),
            FileId { upper: 4, ..id }.windows_bytes()
        );
        assert_ne!(
            id.windows_bytes(),
            FileId { volume: 4, ..id }.windows_bytes()
        );
        assert!(RecordedId::capture(id).matches(id));
        assert!(
            !RecordedId {
                inode: 0,
                identity: None
            }
            .matches(id)
        );
    }

    #[test]
    fn exclusive_publication_keeps_existing_data_and_requires_staging() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("file");
        assert!(publish_new(&dir.path().join("missing"), &path, b"new").is_err());
        assert!(!path.exists());
        publish_new(dir.path(), &path, b"original")?;
        assert_eq!(
            publish_new(dir.path(), &path, b"other").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path)?, b"original");
        assert_eq!(dir.path().read_dir()?.count(), 1);
        Ok(())
    }
}
