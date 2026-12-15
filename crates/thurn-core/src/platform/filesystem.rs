//! File identity and publication. Callers choose the durability boundary so a
//! sync batch need not pay for a flush after each message.
use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    pub volume: u64,
    pub node: u64,
}

pub(crate) fn id(m: &Metadata) -> FileId {
    FileId {
        volume: m.dev(),
        node: m.ino(),
    }
}

pub(crate) fn existing_id(path: &Path) -> io::Result<Option<FileId>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(id(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn changed(m: &Metadata) -> (i64, i64) {
    (m.ctime(), m.ctime_nsec())
}

pub(crate) fn modified_ns(m: &Metadata) -> i64 {
    m.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(m.mtime_nsec())
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn flush_batch(dir: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let file = File::open(dir)?;
        // SAFETY: file owns the descriptor for the duration of the call.
        if unsafe { libc::syncfs(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    sync_dir(dir)
}

/// Publish only if the destination does not exist. A check followed by
/// ordinary rename would race another delivery.
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let a = CString::new(from.as_os_str().as_bytes())?;
    let b = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings live until the exclusive rename completes.
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A private, flushed file on the destination volume. The caller can still
/// choose between replacement, exclusive publication, and rollback.
pub(crate) fn stage(path: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    stage_in(dir, data)
}

fn stage_in(dir: &Path, data: &[u8]) -> io::Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Atomically replace the directory entry. Callers managing a recovery
/// journal sync the parent separately before advancing its state.
pub(crate) fn replace_private(path: &Path, data: &[u8]) -> io::Result<()> {
    stage(path, data)?.persist(path)?;
    Ok(())
}

/// Flush the contents before publication. Require an existing staging
/// directory so missing archive storage cannot be silently recreated.
pub(crate) fn publish_new(dir: &Path, path: &Path, data: &[u8]) -> io::Result<()> {
    stage_in(dir, data)?.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
