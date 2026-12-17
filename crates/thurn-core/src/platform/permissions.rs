#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

// A hard link shares the source inode and its permissions. Copy older
// non-private deliveries instead of propagating their permissions.
pub(crate) fn can_link_private(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.symlink_metadata().is_ok_and(|m| {
            m.is_file() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o077 == 0
        })
    }
    #[cfg(windows)]
    {
        check_path(path).is_ok()
    }
}
