//! A profile-local credential store. Only the derived key lives across calls.
//! Each mutation locks and re-reads the file so a second process cannot
//! overwrite a refresh with a stale snapshot.
use crate::platform::{filesystem, permissions, random};
use anyhow::{Context, Result, ensure};
use chacha20poly1305::{
    XChaCha20Poly1305,
    aead::{Aead, KeyInit},
};
use serde::{Deserialize, Serialize};
use std::{io::Read, path::PathBuf};
use zeroize::{Zeroize, Zeroizing};

// v1: magic, 16-byte scrypt salt, 24-byte XChaCha nonce, authenticated JSON.
// KDF cost is fixed by the version, never supplied by an untrusted file.
const MAGIC: &[u8; 8] = b"THURNV01";
const HEADER: usize = 8 + 16 + 24;
const LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    pub kind: String,
    pub name: String,
    pub value: String,
    pub legacy: bool,
    pub revision: String,
}

impl Drop for Record {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

pub(super) struct Vault {
    path: PathBuf,
    salt: [u8; 16],
    key: Zeroizing<[u8; 32]>,
}

fn read(path: &std::path::Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    permissions::open_regular(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LIMIT && bytes.len() >= HEADER + 16 && bytes.starts_with(MAGIC),
        "Invalid or unsupported Thurn credential vault"
    );
    Ok(bytes)
}

impl Vault {
    pub fn open(path: PathBuf, password: &str, create: bool) -> Result<Self> {
        let mut salt = [0; 16];
        let existing = if create {
            ensure!(
                password.chars().count() >= 12,
                "Use at least 12 characters for the master password."
            );
            random::fill(&mut salt)?;
            None
        } else {
            let bytes = read(&path)?;
            salt.copy_from_slice(&bytes[8..24]);
            Some(bytes)
        };
        let mut key = Zeroizing::new([0; 32]);
        let cost = if super::isolated() { 10 } else { 17 };
        let params = scrypt::Params::new(cost, 8, 1).expect("fixed scrypt parameters");
        scrypt::scrypt(password.as_bytes(), &salt, &params, &mut key[..])
            .map_err(|_| anyhow::anyhow!("Could not derive the vault key"))?;
        let vault = Self { path, salt, key };
        if let Some(bytes) = existing {
            vault.decrypt(&bytes)?;
        } else {
            let bytes = vault.encrypt(&[])?;
            filesystem::stage(&vault.path, &bytes)?
                .persist_noclobber(&vault.path)
                .context("Could not create the vault. An existing vault cannot be overwritten.")?;
            filesystem::sync_dir(vault.path.parent().unwrap())?;
        }
        Ok(vault)
    }

    fn encrypt(&self, records: &[Record]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 24];
        random::fill(&mut nonce)?;
        let plain = Zeroizing::new(serde_json::to_vec(records)?);
        let cipher = XChaCha20Poly1305::new((&*self.key).into());
        let encrypted = cipher
            .encrypt((&nonce).into(), plain.as_slice())
            .map_err(|_| anyhow::anyhow!("Could not encrypt credentials"))?;
        ensure!(
            (HEADER + encrypted.len()) as u64 <= LIMIT,
            "Credential vault is full"
        );
        Ok([&MAGIC[..], &self.salt, &nonce, &encrypted].concat())
    }

    fn decrypt(&self, bytes: &[u8]) -> Result<Vec<Record>> {
        ensure!(
            bytes[8..24] == self.salt,
            "The vault changed. Restart Thurn to unlock it."
        );
        let nonce: &[u8; 24] = bytes[24..HEADER].try_into().unwrap();
        let cipher = XChaCha20Poly1305::new((&*self.key).into());
        let plain = Zeroizing::new(cipher.decrypt(nonce.into(), &bytes[HEADER..]).map_err(
            |_| anyhow::anyhow!("Incorrect master password or damaged credential vault."),
        )?);
        Ok(serde_json::from_slice(&plain)?)
    }

    pub fn records(&self) -> Result<Vec<Record>> {
        self.decrypt(&read(&self.path)?)
    }

    pub fn update(&self, edit: impl FnOnce(&mut Vec<Record>) -> Result<()>) -> Result<()> {
        let dir = self.path.parent().unwrap();
        let lock = filesystem::directory_lock(dir, "vault.lock")?;
        lock.lock()?;
        let mut records = self.records()?;
        edit(&mut records)?;
        filesystem::replace_private(&self.path, &self.encrypt(&records)?)?;
        filesystem::sync_dir(dir)?;
        Ok(())
    }

    pub fn set(&self, kind: &str, name: &str, value: &str, legacy: bool) -> Result<()> {
        self.update(|records| {
            records.retain(|r| r.kind != kind || r.name != name);
            records.push(Record {
                kind: kind.into(),
                name: name.into(),
                value: value.into(),
                legacy,
                revision: uuid::Uuid::new_v4().to_string(),
            });
            Ok(())
        })
    }
}

#[test]
fn vault_is_private_authenticated_and_preserves_other_writers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("vault");
    let password = "long test passphrase";
    let open = |password: &str, create| Vault::open(path.clone(), password, create);
    assert!(open("short", true).is_err());
    let first = open(password, true)?;
    let second = open(password, false)?;
    first.set("password", "account", "secret-password", false)?;
    second.set("oauth", "other.json", "private-refresh-token", false)?;
    let mut bytes = read(&path)?;
    for s in [
        password,
        "account",
        "secret-password",
        "private-refresh-token",
    ] {
        assert!(!bytes.windows(s.len()).any(|w| w == s.as_bytes()));
    }
    assert!(open("wrong password", false).is_err());
    assert!(open(password, true).is_err());
    assert_eq!(open(password, false)?.records()?.len(), 2);
    first.set("password", "account", "secret-password", false)?;
    assert_ne!(read(&path)?[24..HEADER], bytes[24..HEADER]);
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, &bytes)?;
    assert!(open(password, false).is_err());
    assert!(
        first
            .set("password", "account", "replacement", false)
            .is_err()
    );
    assert_eq!(std::fs::read(&path)?, bytes);
    Ok(())
}
