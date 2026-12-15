use super::*;
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};
fn id(m: &Metadata) -> FileId {
    FileId {
        volume: m.dev(),
        node: m.ino(),
        upper: 0,
    }
}

fn changed(m: &Metadata) -> (i64, i64) {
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

pub(crate) fn inspect(_path: &Path, meta: &Metadata) -> io::Result<(FileId, (i64, i64))> {
    Ok((id(meta), changed(meta)))
}

pub(crate) fn handle_id(file: &File) -> io::Result<FileId> {
    Ok(id(&file.metadata()?))
}

pub(crate) fn directory_lock(dir: &Path, _name: &str) -> io::Result<File> {
    File::open(dir)
}
