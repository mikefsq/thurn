use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub(crate) fn private_dir() -> DirBuilder {
    let mut dir = DirBuilder::new();
    dir.mode(0o700);
    dir
}

pub(crate) fn temp_dir(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

/// Reject a symlink in the final component. O_NONBLOCK also prevents a
/// substituted FIFO from hanging the caller before it can check metadata.
pub(crate) fn no_follow() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    opts
}

pub(crate) fn private_file() -> OpenOptions {
    let mut opts = no_follow();
    opts.write(true).mode(0o600);
    opts
}

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let file = no_follow().read(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn signal_file(path: &Path) -> io::Result<File> {
    let file = private_file().create(true).truncate(false).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid signal file",
        ));
    }
    Ok(file)
}

pub(crate) fn mode(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode()
}

/// Validate the directory itself before tightening permissions on an existing one.
pub(crate) fn private_temp_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    private_dir().recursive(true).create(path)?;
    let dir = OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)?;
    let meta = dir.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if mode(&meta) & 0o777 != 0o700 {
        dir.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_files_reject_symlinks_and_do_not_truncate_signals() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        fs::write(&target, b"unchanged")?;
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(no_follow().read(true).open(&link).is_err());
        assert!(signal_file(&link).is_err());
        assert!(
            private_file()
                .create(true)
                .truncate(true)
                .open(&link)
                .is_err()
        );
        signal_file(&target)?;
        assert_eq!(fs::read(target)?, b"unchanged");
        let f = signal_file(&dir.path().join("new"))?;
        assert_eq!(mode(&f.metadata()?) & 0o077, 0);
        Ok(())
    }
}
