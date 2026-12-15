use super::windows::Local;
use std::{io, ptr};
use windows_sys::Win32::Security::Cryptography::*;

const MAGIC: &[u8] = b"Thurn-DPAPI-1\0";

fn transform(input: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
    let source = CRYPT_INTEGER_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI borrows the input for this call and returns a LocalAlloc
    // buffer. Use the current user's keys, never machine-wide protection.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &source,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &source,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let _guard = Local(out.pbData.cast());
    if out.pbData.is_null() || out.cbData == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec())
}

pub(crate) fn encode(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut data = MAGIC.to_vec();
    data.extend(transform(input, true)?);
    Ok(data)
}
pub(crate) fn decode(data: &[u8]) -> io::Result<Vec<u8>> {
    transform(
        data.strip_prefix(MAGIC).ok_or(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unknown token format. Sign in again.",
        ))?,
        false,
    )
}

#[test]
fn protect_large_grant() -> io::Result<()> {
    let token = vec![b'A'; 8192];
    let mut encoded = encode(&token)?;
    assert!(!encoded.windows(64).any(|w| w == &token[..64]));
    assert_eq!(decode(&encoded)?, token);
    *encoded.last_mut().unwrap() ^= 1;
    assert!(decode(&encoded).is_err());
    Ok(())
}
