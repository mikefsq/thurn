#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(unix)]
mod private;
#[cfg(unix)]
pub(crate) use private::*;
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

#[cfg(windows)]
pub(crate) fn prepare_profile(root: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    profile(root)?;
    profile(&root.join("data"))?;
    for suffix in ["config.toml", "data/thurn.db", "data/thurn.db-wal", "data/thurn.db-shm", "data/tokens", "data/credentials-v2"] {
        check_path(&root.join(suffix))?;
    }
    Ok(root.to_owned())
}

#[cfg(windows)]
pub(crate) use windows::profile as private_temp_dir;

pub(crate) fn check_mail_root(_root: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(windows)] {
        anyhow::ensure!(_root.is_absolute(), "Choose an absolute Maildir parent");
        check_path(_root)?;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn mode(_: &std::fs::Metadata) -> u32 { 0 }

pub(crate) fn private_log_file(file: std::fs::File) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(std::io::Error::other("Expected a regular log file without other links"));
        }
        restrict(&file, &meta).map_err(std::io::Error::other)?;
    }
    Ok(file)
}

pub(crate) fn private_state_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    directory(dir).map_err(std::io::Error::other)?;
    #[cfg(windows)]
    profile(dir)?;
    Ok(())
}
