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
    pub(super) fn backup_prefix(&self) -> String {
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
        filesystem::replace_private(file, &self.settings_backup(filename).await?)?;
        Ok(())
    }

    pub async fn settings_backup(&self, filename: &str) -> Result<Vec<u8>> {
        self.bounded_object(&self.backup_key(filename)?).await
    }

    async fn bounded_object(&self, key: &str) -> Result<Vec<u8>> {
        let (length, body) = self.remote.get(key).await?;
        ensure!(length.is_none_or(|n| n <= MAX_BACKUP), "Settings backup exceeds 16 MiB.");
        futures::pin_mut!(body);
        let mut data = Vec::new();
        while let Some(chunk) = body.try_next().await? {
            ensure!(data.len() as u64 + chunk.len() as u64 <= MAX_BACKUP, "Settings backup exceeds 16 MiB.");
            data.extend_from_slice(&chunk);
        }
        ensure!(length.is_none_or(|n| n == data.len() as u64), "Incomplete settings backup.");
        ensure!(!data.is_empty(), "Settings backup is empty.");
        Ok(data)
    }

    // Immutable, ciphertext-addressed objects. No attachment metadata, link
    // generation, object rotation, public ACL, or extra HEAD per change.
    fn sync_prefix(&self, area: &str) -> Result<String> {
        ensure!(matches!(area, "tasks" | "mail" | "annotations" | "preferences" | "contacts" | "calendar" | "subscriptions" | "visibility" | "local-tasks" | "links"), "Invalid private sync area");
        Ok(format!("{}sync/v1/{area}/", self.backup_prefix()))
    }

    pub async fn list_changes(&self, area: &str) -> Result<Vec<String>> {
        let prefix = self.sync_prefix(area)?;
        self.remote.list(&prefix, None, false).await?.into_iter().filter(|key| key.starts_with(&prefix)).map(|key| {
            let id = key.strip_prefix(&prefix).context("Invalid sync response")?;
            ensure!(valid_change(id), "Invalid private sync object");
            Ok(id.to_owned())
        }).collect()
    }

    pub async fn get_change(&self, area: &str, id: &str) -> Result<Vec<u8>> {
        ensure!(valid_change(id), "Invalid private sync object");
        let data = self.bounded_object(&format!("{}{id}", self.sync_prefix(area)?)).await?;
        ensure!(sha_hex(&data) == id, "Damaged private sync object");
        Ok(data)
    }

    pub async fn put_change(&mut self, paths: &Paths, area: &str, encrypted: &[u8]) -> Result<String> {
        ensure!(!self.s.read_only && self.s.enabled, "Storage is disabled or read only");
        ensure!(!encrypted.is_empty() && encrypted.len() as u64 <= MAX_BACKUP, "Invalid private sync batch size");
        let id = sha_hex(encrypted);
        let key = format!("{}{id}", self.sync_prefix(area)?);
        self.private_put(paths,&key,encrypted).await?;
        Ok(id)
    }

    async fn private_put(&mut self, paths:&Paths,key:&str,encrypted:&[u8])->Result<()> {
        ensure!(!self.s.read_only && self.s.enabled, "Storage is disabled or read only");
        ensure!(!encrypted.is_empty() && encrypted.len() as u64 <= MAX_BACKUP,"Invalid application object size");
        let id=sha_hex(encrypted);
        let snapshot = filesystem::stage(&paths.data_dir.join("sync"), encrypted)?;
        self.remote.put(key, tokio::fs::File::from_std(snapshot.reopen()?), encrypted.len() as u64, &id,
            std::collections::BTreeMap::from([("content-type", "application/octet-stream".into())]), None).await
    }
}

fn valid_change(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

// A writer replaces only its own manifest. The shared pulse is an
// invalidation hint. Neither object is used as the authoritative history.
impl Storage {
    pub async fn sync_validator(&self,previous: Option<&str>)->Result<Option<String>>{
        self.remote.validator(&format!("{}sync/v1/manifests/pulse",self.backup_prefix()),previous).await
    }

    pub async fn sync_manifests(&self)->Result<Vec<(String,Vec<u8>)>>{
        let prefix=format!("{}sync/v1/manifests/",self.backup_prefix());
        let mut result=Vec::new();
        for key in self.remote.list(&prefix,None,false).await? {
            let Some(id)=key.strip_prefix(&prefix).filter(|id|uuid::Uuid::parse_str(id).is_ok()) else {continue;};
            result.push((id.to_owned(),self.bounded_object(&key).await?));
        }
        Ok(result)
    }

    pub async fn publish_manifest(&mut self,paths:&Paths,device:uuid::Uuid,bytes:&[u8], changes:bool)->Result<()>{
        let prefix=format!("{}sync/v1/manifests/",self.backup_prefix());
        self.private_put(paths,&format!("{prefix}{device}"),bytes).await?;
        // Account directories are read directly on join. Only wake peers for data edits.
        if !changes { return Ok(()); }
        self.private_put(paths,&format!("{prefix}pulse"),uuid::Uuid::new_v4().as_bytes()).await
    }

    pub async fn application_usage(&self)->Result<(u64,u64,u64,usize)>{
        let prefix=self.backup_prefix();
        let (mut sync,mut backups,mut manifests,mut objects)=(0,0,0,0);
        for (key,size) in self.remote.inventory(&prefix,None,false).await? {
            let Some(name)=key.strip_prefix(&prefix) else {continue;};
            let n=size.context("Storage did not report object sizes")?;
            if name.starts_with("sync/v1/manifests/"){manifests+=n;}
            else if name.starts_with("sync/v1/"){sync+=n;objects+=1;}
            else if name.starts_with("backups/")||valid_filename(name){backups+=n;}
        }
        Ok((sync,backups,manifests,objects))
    }

    pub async fn retire_change(&self,area:&str,id:&str)->Result<()>{
        ensure!(!self.s.read_only && self.s.enabled && valid_change(id),"Invalid sync retirement");
        self.remote.delete(&format!("{}{id}",self.sync_prefix(area)?)).await
    }

    pub async fn save_account_backup(&mut self,paths:&Paths,name:&str,encrypted:&[u8])->Result<()>{
        let key=self.backup_key(name)?;
        ensure!(self.remote.missing(&key).await?,"Account backup already exists");
        self.private_put(paths,&key,encrypted).await?;
        ensure!(self.bounded_object(&key).await?==encrypted,"Could not verify account backup");
        Ok(())
    }

    pub async fn list_snapshots(&self)->Result<Vec<String>>{
        let prefix=format!("{}backups/application/",self.backup_prefix());
        let mut names:Vec<_>=self.remote.list(&prefix,None,false).await?.into_iter()
            .filter_map(|key|key.strip_prefix(&prefix).filter(|n|valid_filename(n)).map(str::to_string)).collect();
        names.reverse();
        Ok(names)
    }

    fn snapshot_key(&self,name:&str)->Result<String>{
        ensure!(valid_filename(name),"Invalid recovery snapshot");
        Ok(format!("{}backups/application/{name}",self.backup_prefix()))
    }

    pub async fn has_snapshot(&self,name:&str)->Result<bool>{
        Ok(!self.remote.missing(&self.snapshot_key(name)?).await?)
    }

    pub async fn snapshot(&self,name:&str)->Result<Vec<u8>>{
        self.bounded_object(&self.snapshot_key(name)?).await
    }

    pub async fn save_snapshot(&mut self,paths:&Paths,name:&str,encrypted:&[u8])->Result<()>{
        let key=self.snapshot_key(name)?;
        self.private_put(paths,&key,encrypted).await?;
        ensure!(self.bounded_object(&key).await?==encrypted,"Could not verify recovery snapshot");
        Ok(())
    }

    pub async fn remove_snapshot(&self,name:&str)->Result<()>{
        ensure!(self.s.enabled&&!self.s.read_only,"Storage is disabled or read only");
        let key=self.snapshot_key(name)?;
        self.remote.delete(&key).await?;
        ensure!(self.remote.missing(&key).await?,"Could not confirm snapshot deletion");
        Ok(())
    }
}
