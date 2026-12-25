//! What the Keys window shows about a key and the identities that use it.
use crate::{
    config::Config,
    crypto::{KeyInfo, Protocol},
};
use std::path::Path;

pub use crate::crypto::{delete_key, list_keys};

pub fn import_file(protocol: Protocol, file: &Path) -> anyhow::Result<(u32, u32)> {
    crate::crypto::import_keys(protocol, &std::fs::read(file)?)
}

pub fn export_public(protocol: Protocol, fingerprint: &str, file: &Path) -> anyhow::Result<()> {
    let data = crate::crypto::export_key(protocol, fingerprint)?;
    Ok(std::fs::write(file, data)?)
}

pub fn lookup(query: String, server: &str) -> Vec<(String, anyhow::Result<Vec<String>>)> {
    crate::crypto::fetch_keys(&[query], server)
}

pub async fn work<T: Send + 'static>(
    task: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    crate::jobs::work("keys", task)
        .await
        .map_err(anyhow::Error::msg)?
}

pub fn when(t: i64) -> String {
    crate::format_local(t, "%Y-%m-%d")
}

/// Group fingerprints in fours for verbal verification.
pub fn grouped(fpr: &str) -> String {
    fpr.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).to_string()).collect::<Vec<_>>().join(" ")
}

pub fn can_assign(k: &KeyInfo) -> bool {
    k.secret && k.can_sign && !k.revoked && !k.disabled && !k.expired
}

pub fn key_state(k: &KeyInfo) -> &'static str {
    if k.revoked { return "Revoked"; }
    if k.expired { return "Expired"; }
    if k.disabled { return "Disabled"; }
    match k.validity.as_str() {
        "yours" => "Ultimate trust",
        "full" => "Fully trusted",
        "marginal" => "Marginal trust",
        "never" => "Untrusted",
        _ => "Trust unknown",
    }
}

pub struct Identity {
    pub account: String,
    pub index: usize,
    pub address: String,
    pub label: String,
    pub assigned: bool,
}

pub fn identities(cfg: &Config, k: &KeyInfo) -> Vec<Identity> {
    let mut result = vec![];
    for a in cfg.mail_accounts() {
        for (index, id) in a.identities.iter().enumerate() {
            let assigned = id.key_for(k.protocol).is_some_and(|s| s.replace(' ', "").eq_ignore_ascii_case(&k.fingerprint));
            result.push(Identity { account: a.name.clone(), index, address: id.address.clone(),
                label: format!("{} · {}", id.address, a.label()), assigned });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Protocol;

    fn sample() -> KeyInfo {
        KeyInfo {
            protocol: Protocol::Pgp, fingerprint: "A012".repeat(10), uids: vec!["second@example.org".into()],
            secret: true, created: 0, expires: None, validity: "full".into(), revoked: false,
            expired: false, disabled: false, can_sign: true, can_encrypt: true,
        }
    }

    #[test]
    fn signing_requires_a_usable_private_key() {
        let key = sample();
        assert!(can_assign(&key));
        assert_eq!(key_state(&key), "Fully trusted");
        assert!(!can_assign(&KeyInfo { secret: false, ..sample() }));
        assert!(!can_assign(&KeyInfo { can_sign: false, ..sample() }));
        for (key, state) in [(KeyInfo { revoked: true, ..sample() }, "Revoked"),
            (KeyInfo { expired: true, ..sample() }, "Expired"), (KeyInfo { disabled: true, ..sample() }, "Disabled")] {
            assert_eq!(key_state(&key), state);
            assert!(!can_assign(&key));
        }
    }
}
