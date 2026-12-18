//! Record download origin independently of the decision to launch a file.
use std::path::Path;

#[cfg(windows)]
fn mark(path: &Path) -> std::io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n")
}

#[cfg(target_os = "macos")]
fn mark(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let value = format!("0083;{:08x};Thurn;", jiff::Timestamp::now().as_second());
    // SAFETY: both strings are NUL-terminated and value lives through the call.
    let rc = unsafe {
        libc::setxattr(
            path.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Return a status warning only for unexpected failures. Never log a filename.
pub(crate) fn mark_from_mail(_path: &Path) -> Option<&'static str> {
    #[cfg(any(windows, target_os = "macos"))]
    if let Err(e) = mark(_path) {
        // Windows filesystems without named streams can return ERROR_INVALID_NAME.
        if e.kind() == std::io::ErrorKind::Unsupported
            || (cfg!(windows) && matches!(e.raw_os_error(), Some(1 | 50 | 123)))
        {
            log::debug!("Download origin marks unsupported");
        } else {
            log::warn!("Could not mark attachment as downloaded ({:?})", e.kind());
            return Some("Saved, but the system could not mark this file as coming from email.");
        }
    }
    None
}

#[cfg(all(test, any(windows, target_os = "macos")))]
#[test]
fn mail_origin_on_native_volume() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("invoice.pdf");
    std::fs::write(&path, b"fixture")?;
    mark(&path)?;
    #[cfg(windows)]
    assert_eq!(std::fs::read(root.path().join("invoice.pdf:Zone.Identifier"))?, b"[ZoneTransfer]\r\nZoneId=3\r\n");
    #[cfg(target_os = "macos")]
    {
        let output =
            std::process::Command::new("/usr/bin/xattr").args(["-p", "com.apple.quarantine"]).arg(&path).output()?;
        assert!(output.status.success() && output.stdout.starts_with(b"0083;"));
    }
    assert_eq!(std::fs::read(&path)?, b"fixture");
    Ok(())
}
