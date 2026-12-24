//! Private application backups use a separate namespace from shared attachments.
use super::*;
use futures::TryStreamExt;

const MAX_BACKUP: u64 = 16 * 1024 * 1024;

/// Portable filename with a UTC timestamp; the setup name is supplied by the user.
pub fn settings_backup_filename(name: &str, time: jiff::Timestamp) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty() && name.len() <= 100 && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && name.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric()), "Use a backup name starting with a letter or number, with only letters, numbers, dots, hyphens or underscores (up to 100 characters).");
    Ok(format!("{name}_{}{:09}Z.backup", time.strftime("%Y%m%dT%H%M%S"), time.subsec_nanosecond()))
}

fn valid_filename(name: &str) -> bool {
    name.len() <= 200 && name.ends_with(".backup") && name.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

impl<R: ObjectStore> Storage<R> {
    fn backup_prefix(&self) -> String {
        let prefix = self.s.prefix.trim_matches('/');
        format!("{}thurn/application/", if prefix.is_empty() { String::new() } else { format!("{prefix}/") })
    }

    fn backup_key(&self, filename: &str) -> Result<String> {
        ensure!(valid_filename(filename), "Invalid backup filename.");
        Ok(format!("{}{filename}", self.backup_prefix()))
    }

    /// Includes the former settings.backup object, when present.
    pub async fn list_settings_backups(&self) -> Result<Vec<String>> {
        let prefix = self.backup_prefix();
        let mut names: Vec<_> = self.remote.list(&prefix, None, false).await?.into_iter()
            .filter_map(|key| key.strip_prefix(&prefix).filter(|name| valid_filename(name)).map(str::to_owned)).collect();
        names.sort_by(|a, b| b.rsplit_once('_').map(|(_, t)| t).cmp(&a.rsplit_once('_').map(|(_, t)| t)).then(a.cmp(b)));
        Ok(names)
    }

    pub async fn delete_settings_backup(&self, filename: &str) -> Result<()> {
        ensure!(!self.s.read_only, "This storage account is read only.");
        let key = self.backup_key(filename)?;
        self.remote.delete(&key).await?;
        ensure!(self.remote.missing(&key).await?, "Storage did not remove the backup. Refresh and try again.");
        Ok(())
    }

    /// Upload an already-created encrypted backup. No public link is generated.
    pub async fn send_settings_backup(&mut self, file: &Path, filename: &str) -> Result<()> {
        ensure!(!self.s.read_only, "This storage account is read only.");
        let key = self.backup_key(filename)?;
        ensure!(self.remote.missing(&key).await?, "A backup with this name already exists. Create a new timestamped backup.");
        ensure!(fs::metadata(file)?.len() <= MAX_BACKUP, "Settings backup exceeds 16 MiB.");
        let data = fs::read(file)?;
        ensure!(data.len() as u64 <= MAX_BACKUP, "Settings backup exceeds 16 MiB.");
        // Upload exactly the bytes hashed, even if the selected file is replaced.
        let snapshot = filesystem::stage(file, &data)?;
        let hash = sha_hex(&data);
        let size = data.len() as u64;
        drop(data);
        let input = tokio::fs::File::from_std(snapshot.reopen()?);
        self.remote.put(&key, input, size, &hash,
            std::collections::BTreeMap::from([("content-type", "application/octet-stream".into())]), None).await
    }

    /// Save only after the complete bounded response arrives. Existing local files survive failures.
    pub async fn fetch_settings_backup(&self, file: &Path, filename: &str) -> Result<()> {
        let key = self.backup_key(filename)?;
        let (length, body) = self.remote.get(&key).await?;
        ensure!(length.is_none_or(|n| n <= MAX_BACKUP), "Settings backup exceeds 16 MiB.");
        futures::pin_mut!(body);
        let mut data = Vec::new();
        while let Some(chunk) = body.try_next().await? {
            ensure!(data.len() as u64 + chunk.len() as u64 <= MAX_BACKUP, "Settings backup exceeds 16 MiB.");
            data.extend_from_slice(&chunk);
        }
        ensure!(length.is_none_or(|n| n == data.len() as u64), "Incomplete settings backup.");
        ensure!(!data.is_empty(), "Settings backup is empty.");
        filesystem::replace_private(file, &data)?;
        Ok(())
    }
}
