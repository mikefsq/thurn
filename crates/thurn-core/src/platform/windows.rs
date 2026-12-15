//! Win32 string and allocation boundaries.
use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::Foundation::LocalFree;

pub(crate) fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut result: Vec<u16> = s.encode_wide().collect();
    if result.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    result.push(0);
    Ok(result)
}

// Use extended paths for native calls, as Rust does for long absolute paths.
pub(crate) fn filename(path: &Path) -> io::Result<Vec<u16>> {
    let path = std::path::absolute(path)?;
    let s = path.as_os_str();
    if path.as_os_str().len() < 240 || s.as_encoded_bytes().starts_with(br"\\?\") {
        return wide(s);
    }
    let mut name = std::ffi::OsString::from(r"\\?\");
    if let Some(unc) = s.to_str().and_then(|s| s.strip_prefix(r"\\")) {
        name.push(r"UNC\");
        name.push(unc);
    } else {
        name.push(s);
    }
    wide(&name)
}

pub(crate) struct Local(pub *mut std::ffi::c_void);
impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the wrapped pointer was allocated by a LocalAlloc API.
        unsafe {
            LocalFree(self.0);
        }
    }
}
