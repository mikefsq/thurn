//! Profile locations and private files kept there.
use std::path::PathBuf;

/// `THURN_<name>` from the environment: HOME, LOG, KEYRING.
pub fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("THURN_{name}"))
}

/// A path with `~` for the home folder.
pub fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/").or_else(|| (p == "~").then_some("")) {
        Some(rest) => directories::BaseDirs::new().map(|b| b.home_dir().join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

/// Where thurn keeps its files. `THURN_HOME` overrides the platform default
/// (useful for tests and for keeping several setups apart).
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> anyhow::Result<Self> {
        if let Some(home) = env("HOME") {
            let home = PathBuf::from(home);
            #[cfg(windows)]
            let home = crate::platform::permissions::prepare_profile(&std::path::absolute(home)?)?;
            return Ok(Self { config_file: home.join("config.toml"), data_dir: home.join("data") });
        }
        let dirs = directories::ProjectDirs::from("", "", "thurn")
            .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
        #[cfg(windows)]
        {
            let home = crate::platform::permissions::prepare_profile(dirs.data_local_dir())?;
            Ok(Self { config_file: home.join("config.toml"), data_dir: home.join("data") })
        }
        #[cfg(unix)]
        Ok(Self { config_file: dirs.config_dir().join("config.toml"), data_dir: dirs.data_dir().to_path_buf() })
    }

    pub fn db(&self) -> PathBuf {
        self.data_dir.join("thurn.db")
    }
    /// Default Maildir root for external clients. Accounts with a custom mail_dir use their
    /// configured root.
    pub fn mail(&self) -> PathBuf {
        self.data_dir.join("mail")
    }

    /// Where each account's mail folder is: its `mail_dir`, else `mail()`.
    /// Read from the config file as it is now.
    pub fn mail_roots(&self) -> std::collections::HashMap<String, PathBuf> {
        self.read_mail_roots().unwrap_or_default()
    }

    pub fn read_mail_roots(&self) -> anyhow::Result<std::collections::HashMap<String, PathBuf>> {
        Ok(self.mail_locations()?.0.into_iter().map(|(name, mut path)| {
            path.pop();
            (name, path)
        }).collect())
    }

    /// Full paths to the managed account directories, and separate local archives.
    pub fn mail_locations(&self) -> anyhow::Result<(std::collections::HashMap<String, PathBuf>, Vec<crate::config::LocalMailbox>)> {
        let (accounts, local) = crate::config::Bootstrap::read(&self.config_file)?.locations()?;
        Ok((accounts
            .into_iter()
            .filter(|a| !a.mail_archived)
            .map(|a| {
                let root = a.mail_dir.filter(|d| !d.trim().is_empty()).map(|d| expand_home(d.trim())).unwrap_or_else(|| self.mail());
                crate::platform::permissions::check_mail_root(&root)?;
                let leaf = match a.maildir_name {
                    Some(leaf) => { crate::maildir::validate_name(&leaf)?; PathBuf::from(leaf) }
                    None => crate::maildir::account_dir(&a.name),
                };
                Ok((a.name, root.join(leaf)))
            })
            .collect::<anyhow::Result<_>>()?, local))
    }
    /// Calendar invites land here as plain .ics files for a calendar app to pick up.
    pub fn invites(&self) -> PathBuf {
        self.data_dir.join("invites")
    }
    /// Whether these are the standard places (not `THURN_HOME` or a test's).
    pub fn standard(&self) -> bool {
        env("HOME").is_none()
            && directories::ProjectDirs::from("", "", "thurn").is_some_and(|d| if cfg!(windows) { d.data_local_dir().join("data") == self.data_dir } else { d.data_dir() == self.data_dir })
    }

    /// The log file (see `logging`): with the standard places in the XDG
    /// state folder (~/.local/state/thurn), else next to the data.
    pub fn log(&self) -> PathBuf {
        if self.standard()
            && let Some(dir) = directories::ProjectDirs::from("", "", "thurn").and_then(|d| d.state_dir().map(|p| p.to_path_buf()))
        {
            return dir.join("thurn.log");
        }
        self.data_dir.join("thurn.log")
    }

    /// Store editor drafts, exported attachments, and drag files under XDG_RUNTIME_DIR/thurn when
    /// available. Otherwise use the data directory.
    pub fn tmp(&self) -> PathBuf {
        if self.standard()
            && let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir())
        {
            return run.join("thurn");
        }
        self.data_dir.join("tmp")
    }
    pub fn credentials(&self) -> PathBuf {
        self.data_dir.join("credentials-v2")
    }
    pub fn tokens(&self) -> PathBuf {
        self.data_dir.join("tokens")
    }
}

/// Replace a private UI state file without a predictable staging pathname.
pub fn save_ui_state(path: &std::path::Path, state: &str) -> std::io::Result<()> {
    crate::platform::filesystem::replace_private(path, state.as_bytes())
}

/// An editor or browser file in the profile's private temporary directory.
/// TempPath owns cleanup even if the editor replaces the file by renaming.
pub struct PrivateText(tempfile::TempPath);

impl PrivateText {
    pub fn create(paths: &Paths, stem: &str, ext: &str, text: &str) -> std::io::Result<Self> {
        use crate::platform::permissions;
        use std::io::Write;
        if !stem.bytes().chain(ext.bytes()).all(|b| b.is_ascii_alphanumeric()) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let dir = paths.tmp();
        permissions::private_temp_dir(&dir)?;
        let mut file = tempfile::Builder::new()
            .prefix(&format!("{stem}-")).suffix(&format!(".{ext}")).rand_bytes(16)
            .make_in(dir, |p| permissions::private_file().create_new(true).open(p))?;
        file.write_all(text.as_bytes())?;
        Ok(Self(file.into_temp_path()))
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn read(&self) -> std::io::Result<String> {
        std::io::read_to_string(crate::platform::permissions::open_regular(self.path())?)
    }

    pub fn keep(mut self) -> PathBuf {
        self.0.disable_cleanup(true);
        self.path().to_owned()
    }
}

impl Drop for PrivateText {
    fn drop(&mut self) {
        let mut backup = self.path().as_os_str().to_owned();
        backup.push("~");
        let _ = std::fs::remove_file(backup);
    }
}

#[cfg(test)]
mod private_text_tests {
    use super::*;
    use std::{fs, io};

    fn profile(dir: &tempfile::TempDir) -> Paths {
        Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().to_owned() }
    }

    #[test]
    fn editor_replacement_and_cleanup_leave_other_files_alone() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(&home);
        let draft = PrivateText::create(&paths, "draft", "txt", "original")?;
        let kept = PrivateText::create(&paths, "draft", "txt", "retain")?.keep();
        let path = draft.path().to_owned();
        assert_ne!(path, kept);
        let sibling = paths.tmp().join("other");
        fs::create_dir(&sibling)?;
        let backup = path.with_extension("txt~");
        fs::rename(&path, &backup)?;
        fs::write(&path, "replacement")?;
        assert_eq!(draft.read()?, "replacement");
        drop(draft);
        assert!(!path.exists() && !backup.exists());
        assert!(sibling.is_dir());
        assert_eq!(fs::read_to_string(kept)?, "retain");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn private_text_rejects_links_and_secures_existing_directory() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir()?;
        let paths = profile(&home);
        let dir = paths.tmp();
        let other = home.path().join("other");
        fs::create_dir(&other)?;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755))?;
        symlink(&other, &dir)?;
        let create = || PrivateText::create(&paths, "edit", "vcf", "private");
        assert!(create().is_err());
        assert_eq!(other.metadata()?.permissions().mode() & 0o777, 0o755);
        fs::remove_file(&dir)?;
        fs::rename(other, &dir)?;
        let file = create()?;
        assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);
        assert_eq!(file.path().metadata()?.permissions().mode() & 0o777, 0o600);
        let collision = crate::platform::permissions::private_file().create_new(true).open(file.path());
        assert_eq!(collision.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(file.read()?, "private");
        fs::remove_file(file.path())?;
        symlink(home.path().join("config.toml"), file.path())?;
        fs::write(&paths.config_file, "other")?;
        assert!(file.read().is_err());
        drop(file);
        assert_eq!(fs::read_to_string(paths.config_file)?, "other");
        Ok(())
    }
}

#[test]
fn ui_state_replaces_atomically() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ui");
    save_ui_state(&path, "original")?;
    #[cfg(unix)]
    let old = std::fs::File::open(&path)?;
    save_ui_state(&path, "second")?;
    assert_eq!(std::fs::read_to_string(&path)?, "second");
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        assert_ne!(old.metadata()?.ino(), path.metadata()?.ino());
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    }
    Ok(())
}
