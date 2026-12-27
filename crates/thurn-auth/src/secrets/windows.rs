//! Store passwords in Credential Manager. OAuth grants are encrypted in the
//! profile separately so refreshes are independent of the credential size limit.
use super::enabled;
use crate::platform::windows::wide;
use anyhow::{Result, ensure};
use std::{io, ptr};
use windows_sys::Win32::{Foundation::ERROR_NOT_FOUND, Security::Credentials::*};

const PREFIX: &str = "dev.thurn.Mail.v1/";
fn target(kind: &str, name: &str) -> String {
    // Target names are case-insensitive. Encode the original key losslessly.
    let key: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    format!("{PREFIX}{kind}/{key}")
}
fn parse(target: &str) -> Option<(String, String)> {
    let (kind, key) = target.strip_prefix(PREFIX)?.split_once('/')?;
    if !matches!(kind, "dav" | "cal" | "password" | "client_secret" | "sharing" | super::SYNC_PASSWORD)
        || key.is_empty()
        || !key.len().is_multiple_of(2)
        || !key.is_ascii()
    {
        return None;
    }
    let bytes = (0..key.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&key[i..i + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    let name = String::from_utf8(bytes).ok()?;
    Some((kind.to_string(), name))
}

struct Credentials(*mut std::ffi::c_void);
impl Drop for Credentials {
    fn drop(&mut self) {
        // SAFETY: only wraps the single buffer returned by CredRead/Enumerate.
        unsafe {
            CredFree(self.0);
        }
    }
}
fn missing<T>(absent: T) -> Result<T> {
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
        Ok(absent)
    } else {
        Err(error.into())
    }
}

pub fn available() -> bool {
    enabled() && entries().is_ok()
}
pub fn contains(kind: &str, name: &str) -> bool {
    read(kind, name, |_| Ok(())).ok().flatten().is_some()
}

fn read<T>(kind: &str, name: &str, f: impl FnOnce(&CREDENTIALW) -> Result<T>) -> Result<Option<T>> {
    if !enabled() {
        return Ok(None);
    }
    let key = wide(target(kind, name).as_ref())?;
    let mut cred = ptr::null_mut();
    // SAFETY: key is terminated, and the guard owns the returned credential
    // through the closure. The closure can only return owned data.
    if unsafe { CredReadW(key.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) } == 0 {
        return missing(None);
    }
    let _guard = Credentials(cred.cast());
    Ok(Some(f(unsafe { &*cred })?))
}

pub(crate) fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    read(kind, name, |c| {
        ensure!(
            c.CredentialBlobSize > 0 && !c.CredentialBlob.is_null(),
            "Invalid Thurn credential"
        );
        // SAFETY: CredReadW provides the byte count and owns the memory.
        let bytes =
            unsafe { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize) };
        ensure!(bytes[0] <= 1, "Unknown credential version");
        Ok((String::from_utf8(bytes[1..].to_vec())?, bytes[0] != 0))
    })
}

pub(crate) fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    ensure!(enabled(), "Credential Manager disabled for this profile");
    ensure!(
        matches!(kind, "dav" | "cal" | "password" | "client_secret" | "sharing" | super::SYNC_PASSWORD),
        "Unknown credential kind"
    );
    let mut key = wide(target(kind, name).as_ref())?;
    let mut bytes = vec![u8::from(legacy)];
    bytes.extend_from_slice(secret.as_bytes());
    ensure!(
        bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        "Credential exceeds Windows size limit"
    );
    let c = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: key.as_mut_ptr(),
        CredentialBlob: bytes.as_mut_ptr(),
        CredentialBlobSize: bytes.len() as u32,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: both buffers remain alive until CredWriteW returns.
    if unsafe { CredWriteW(&c, 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn delete(kind: &str, name: &str) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let key = wide(target(kind, name).as_ref())?;
    if unsafe { CredDeleteW(key.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        return missing(());
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Entry {
    pub kind: String,
    pub name: String,
    modified: u64,
}

fn modified(c: &CREDENTIALW) -> u64 {
    ((c.LastWritten.dwHighDateTime as u64) << 32) | c.LastWritten.dwLowDateTime as u64
}

pub(crate) fn entries() -> Result<Vec<Entry>> {
    if !enabled() {
        return Ok(vec![]);
    }
    let filter = wide(format!("{PREFIX}*").as_ref())?;
    let mut count = 0;
    let mut list = ptr::null_mut();
    // SAFETY: the API returns count pointers and terminated target names.
    // The guard owns the entire array while metadata is copied.
    if unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut list) } == 0 {
        return missing(vec![]);
    }
    let _guard = Credentials(list.cast());
    let mut result = Vec::new();
    for &p in unsafe { std::slice::from_raw_parts(list, count as usize) } {
        let c = unsafe { &*p };
        if c.Type != CRED_TYPE_GENERIC || c.TargetName.is_null() {
            continue;
        }
        let target = unsafe {
            let mut n = 0;
            while *c.TargetName.add(n) != 0 {
                n += 1;
            }
            String::from_utf16(std::slice::from_raw_parts(c.TargetName, n))?
        };
        if let Some((kind, name)) = parse(&target) {
            result.push(Entry {
                kind,
                name,
                modified: modified(c),
            });
        }
    }
    result.sort();
    Ok(result)
}
pub(crate) fn delete_entries(items: &[Entry]) -> Result<()> {
    ensure!(items.is_empty() || enabled(), "Credential Manager disabled");
    for item in items {
        if let Some(time) = read(&item.kind, &item.name, |c| Ok(modified(c)))? {
            ensure!(time == item.modified, "Credential changed during cleanup");
            delete(&item.kind, &item.name)?;
        }
    }
    Ok(())
}

#[test]
fn target_keys_round_trip() {
    for name in ["a", "A", "Wörk 日本語"] {
        assert_eq!(
            parse(&target("cal", name)),
            Some(("cal".to_string(), name.to_string()))
        );
    }
    assert!(!target("cal", "a").eq_ignore_ascii_case(&target("cal", "A")));
    let kind = super::SYNC_PASSWORD;
    assert_eq!(parse(&target(kind, "profile")), Some((kind.into(), "profile".into())));
    assert!(parse("unrelated").is_none());
}
