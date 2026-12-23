//! Backup restore stages encrypted files on Windows. Unix uses the keyring rollback list.
use crate::{Paths, oauth::store_key};
use anyhow::Result;
#[cfg(windows)] use crate::platform::filesystem::stage;
#[cfg(windows)] use std::path::PathBuf;

#[derive(Default)]
pub(crate) struct Tokens {
    #[cfg(unix)] pending: Vec<(String, String)>,
    #[cfg(windows)] pending: Vec<(PathBuf, tempfile::NamedTempFile, Option<tempfile::TempPath>)>,
    #[cfg(windows)] installed: Vec<(PathBuf, Option<tempfile::TempPath>)>,
}

impl Tokens {
    pub(crate) fn stage(&mut self, paths: &Paths, key: store_key::Key, value: String) -> Result<()> {
        let previous = store_key::read(paths, &key)?;
        #[cfg(windows)]
        {
            let path = paths.credentials().join(format!("{}.json", key.name()));
            let incoming = stage(&path, &crate::oauth::encode_token(value.as_bytes())?)?;
            let backup = if previous.is_some() { Some(stage(&path, &std::fs::read(&path)?)?.into_temp_path()) } else { None };
            self.pending.push((path, incoming, backup));
        }
        #[cfg(unix)]
        {
            drop(previous);
            self.pending.push((key.name(), value));
        }
        Ok(())
    }

    pub(crate) fn install(&mut self, _restore: impl FnMut(&str, &str) -> Result<()>) -> Result<()> {
        #[cfg(unix)] let mut restore = _restore;
        #[cfg(windows)]
        for (path, incoming, backup) in self.pending.drain(..) {
            incoming.persist(&path)?;
            self.installed.push((path, backup));
        }
        #[cfg(unix)]
        for (name, token) in self.pending.drain(..) {
            restore(&name, &token)?;
        }
        Ok(())
    }

    pub(crate) fn rollback(self, _recovery: &mut Vec<String>) {
        #[cfg(windows)]
        for (path, previous) in self.installed.into_iter().rev() {
            if let Some(file) = previous {
                if let Err(e) = file.persist(&path) {
                    let cause = e.error;
                    let backup = e.path.keep().map(|p| p.display().to_string()).unwrap_or_else(|e| e.to_string());
                    _recovery.push(format!("{}: {cause}. Previous token: {backup}", path.display()));
                }
            } else if let Err(e) = std::fs::remove_file(&path) {
                _recovery.push(format!("{}: {e}", path.display()));
            }
        }
    }
}
