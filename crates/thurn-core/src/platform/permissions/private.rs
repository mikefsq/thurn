//! Owner-only checks for Unix files and directories.
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, openat};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

pub(crate) fn owner(meta: &fs::Metadata) -> bool {
    meta.uid() == rustix::process::geteuid().as_raw()
}

// Never grant access that the owner did not already have.
pub(crate) fn restrict(file: &File, meta: &fs::Metadata) -> Result<bool> {
    ensure!(owner(meta), "Thurn storage belongs to another user");
    let mode = meta.mode() & if meta.is_dir() { 0o700 } else { 0o600 };
    if meta.mode() & 0o7777 == mode {
        return Ok(false);
    }
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(true)
}

pub(crate) fn directory(path: &Path) -> Result<Option<File>> {
    let file = match openat(
        rustix::fs::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.with_context(|| format!("Open private directory {}", path.display()))?,
    };
    let meta = file.metadata()?;
    ensure!(meta.is_dir(), "Expected a directory at {}", path.display());
    restrict(&file, &meta).with_context(|| format!("Protect {}", path.display()))?;
    Ok(Some(file))
}
