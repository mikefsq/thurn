use anyhow::Result;
use sha2::{Digest, Sha256};

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    crate::platform::random::fill(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn new_uid() -> String {
    let mut h = random_hex(16).unwrap_or_else(|_| format!("{:032x}", jiff::Timestamp::now().as_nanosecond()));
    h.replace_range(12..13, "4");
    let variant = u8::from_str_radix(&h[16..17], 16).unwrap() & 3;
    h.replace_range(16..17, ["8", "9", "a", "b"][variant as usize]);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// SHA-256 of some bytes, in hex (as `invite_sources` and the index keep it).
pub fn digest(bytes: &[u8]) -> String {
    sha_hex(bytes)
}

pub(crate) fn sha_hex(raw: &[u8]) -> String {
    hash_string(&Sha256::digest(raw))
}

pub(crate) fn hash_string(hash: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(hash.len() * 2);
    for byte in hash {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

#[test]
fn uids_are_v4_shaped() {
    let id = new_uid();
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "4");
    assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    assert_ne!(id, new_uid());
}
