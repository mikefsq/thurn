//! Private application backups use a separate namespace from shared attachments.
use super::*;
use futures::TryStreamExt;

pub const DEFAULT_PROFILE: &str = "Default";
const PROFILE_MARKER: &str = "profile.v1";

fn profile_object(key: &str) -> bool {
    key == PROFILE_MARKER || key.starts_with("sync/v1/") || valid_filename(key)
}

pub fn validate_profile(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 64 && name.trim() == name
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b" _-".contains(&b)),
        "Use a profile name of up to 64 characters, beginning with a letter or number. Use letters, numbers, spaces, hyphens or underscores."
    );
    Ok(())
}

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
    pub fn with_profile(mut self, profile: &str) -> Result<Self> {
        validate_profile(profile)?;
        self.profile = profile.to_owned();
        Ok(self)
    }

    pub async fn profiles(&self) -> Result<Vec<String>> {
        let root = self.profile_root();
        let keys = self.remote.list(&root, None, false).await?;
        let names: std::collections::BTreeSet<_> = keys.iter().filter_map(|key| {
            let (name, rest) = key.strip_prefix(&root)?.split_once('/')?;
            (validate_profile(name).is_ok() && profile_object(rest))
                .then(|| name.to_owned())
        }).collect();
        Ok(names.into_iter().collect())
    }

    pub async fn profile_exists(&self) -> Result<bool> {
        let prefix = self.backup_prefix();
        Ok(self.remote.list(&prefix, None, false).await?.iter()
            .any(|key| key.strip_prefix(&prefix).is_some_and(profile_object)))
    }

    // The encrypted marker lets a second device verify a password even
    // before the first sync. Earlier releases wrote a single byte instead.
    fn marker_text(&self) -> String {
        format!("thurn-sync-profile-v1/{}", self.profile)
    }

    pub async fn check_profile_marker(&self, pass: &str) -> Result<bool> {
        let key = format!("{}{PROFILE_MARKER}", self.backup_prefix());
        if self.remote.missing(&key).await? { return Ok(false); }
        let bytes = self.bounded_object(&key).await?;
        if bytes == b"1" { return Ok(false); }
        let text = crate::secrets::open_backup(pass, &bytes)
            .context("Check the profile password. Thurn could not unlock this profile.")?;
        ensure!(text.as_slice() == self.marker_text().as_bytes(), "Invalid sync profile marker");
        Ok(true)
    }

    /// Verify old profiles against an encrypted change. Independently encrypted
    /// manual backups do not establish a sync password.
    pub async fn verify_profile(&self, pass: &str) -> Result<bool> {
        if self.check_profile_marker(pass).await? { return Ok(true); }
        let prefix = self.backup_prefix();
        let keys = self.remote.list(&prefix, None, false).await?;
        let mut found = false;
        for key in keys {
            let Some(rest) = key.strip_prefix(&prefix).filter(|s| profile_object(s)) else { continue };
            found = true;
            if let Some((area, id)) = rest.strip_prefix("sync/v1/").and_then(|s| s.split_once('/'))
                && area != "manifests" && valid_change(id)
            {
                let bytes = self.get_change(area, id).await?;
                crate::secrets::open_backup(pass, &bytes)
                    .context("Check the profile password. Thurn could not unlock existing sync data.")?;
                return Ok(true);
            }
        }
        ensure!(found, "Profile no longer available. Refresh the list.");
        Ok(false)
    }

    pub async fn create_profile(&mut self, paths: &Paths, pass: &str) -> Result<()> {
        ensure!(self.s.enabled && !self.s.read_only, "Choose an enabled, writable storage account.");
        ensure!(!self.profile_exists().await?, "This profile already exists. Refresh the list and select it.");
        let key = format!("{}{PROFILE_MARKER}", self.backup_prefix());
        let marker = crate::secrets::seal_backup(pass, self.marker_text().as_bytes())?;
        self.private_put(paths, &key, &marker).await?;
        ensure!(self.bounded_object(&key).await? == marker, "Could not verify the new profile.");
        Ok(())
    }

    pub(super) fn backup_prefix(&self) -> String {
        format!("{}{}/", self.profile_root(), self.profile)
    }

    fn profile_root(&self) -> String {
        let prefix = self.s.prefix.trim_matches('/');
        format!("{}thurn/application/profiles/", if prefix.is_empty() { String::new() } else { format!("{prefix}/") })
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
        ensure!(fs::metadata(file)?.len() <= MAX_BACKUP, "Backup exceeds 16 MiB.");
        let data = fs::read(file)?;
        ensure!(data.len() as u64 <= MAX_BACKUP, "Backup exceeds 16 MiB.");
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
        ensure!(length.is_none_or(|n| n <= MAX_BACKUP), "Backup exceeds 16 MiB.");
        futures::pin_mut!(body);
        let mut data = Vec::new();
        while let Some(chunk) = body.try_next().await? {
            ensure!(data.len() as u64 + chunk.len() as u64 <= MAX_BACKUP, "Backup exceeds 16 MiB.");
            data.extend_from_slice(&chunk);
        }
        ensure!(length.is_none_or(|n| n == data.len() as u64), "Incomplete backup.");
        ensure!(!data.is_empty(), "Settings backup is empty.");
        Ok(data)
    }

    // Immutable, ciphertext-addressed objects. No attachment metadata, link
    // generation, object rotation, public ACL, or extra HEAD per change.
    fn sync_prefix(&self, area: &str) -> Result<String> {
        ensure!(matches!(area, "profiles" | "tasks" | "mail" | "annotations" | "preferences" | "contacts" | "calendar" | "subscriptions" | "visibility" | "local-tasks" | "links"), "Invalid sync area");
        Ok(format!("{}sync/v1/{area}/", self.backup_prefix()))
    }

    pub async fn list_changes(&self, area: &str) -> Result<Vec<String>> {
        let prefix = self.sync_prefix(area)?;
        self.remote.list(&prefix, None, false).await?.into_iter().filter(|key| key.starts_with(&prefix)).map(|key| {
            let id = key.strip_prefix(&prefix).context("Invalid sync response")?;
            ensure!(valid_change(id), "Invalid sync object");
            Ok(id.to_owned())
        }).collect()
    }

    pub async fn get_change(&self, area: &str, id: &str) -> Result<Vec<u8>> {
        ensure!(valid_change(id), "Invalid sync object");
        let data = self.bounded_object(&format!("{}{id}", self.sync_prefix(area)?)).await?;
        ensure!(sha_hex(&data) == id, "Damaged sync object");
        Ok(data)
    }

    pub async fn put_change(&mut self, paths: &Paths, area: &str, encrypted: &[u8]) -> Result<String> {
        ensure!(!self.s.read_only && self.s.enabled, "Storage is disabled or read only");
        ensure!(!encrypted.is_empty() && encrypted.len() as u64 <= MAX_BACKUP, "Invalid sync batch size");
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
        let mut fields = std::collections::BTreeMap::from([("content-type", "application/octet-stream".into())]);
        // Never replace another device's password in a concurrent creation.
        if key.ends_with("/profile.v1") { fields.insert("if-none-match", "*".into()); }
        self.remote.put(key, tokio::fs::File::from_std(snapshot.reopen()?), encrypted.len() as u64, &id, fields, None).await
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

    pub async fn save_backup(&mut self,paths:&Paths,name:&str,encrypted:&[u8])->Result<()>{
        let key=self.backup_key(name)?;
        ensure!(self.remote.missing(&key).await?,"Backup already exists");
        self.private_put(paths,&key,encrypted).await?;
        ensure!(self.bounded_object(&key).await?==encrypted,"Could not verify backup");
        Ok(())
    }
}
