use crate::platform::windows::{Local, filename};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path},
};
use windows_sys::{
    Win32::{
        Security::{Authorization::*, SECURITY_ATTRIBUTES},
        Storage::FileSystem::*,
    },
    core::w,
};

fn validate(meta: &fs::Metadata) -> io::Result<()> {
    if meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unexpected link or device",
        ));
    }
    Ok(())
}

pub(crate) fn check_path(path: &Path) -> io::Result<()> {
    use std::path::Prefix::*;
    for c in path.components() {
        match c {
            Component::Prefix(p)
                if !matches!(
                    p.kind(),
                    Disk(_) | VerbatimDisk(_) | UNC(..) | VerbatimUNC(..)
                ) =>
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Component::Normal(n) if n.as_encoded_bytes().contains(&b':') => {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Component::ParentDir => return Err(io::ErrorKind::InvalidInput.into()),
            _ => {}
        }
    }
    for parent in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(parent) {
            Ok(m) => validate(&m)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn attributes(path: &Path) -> io::Result<File> {
    check_path(path)?;
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    validate(&f.metadata()?)?;
    Ok(f)
}

/// Validate the profile without rewriting ACLs on directories supplied by the user.
pub(crate) fn profile(path: &Path) -> io::Result<()> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Security::*;
    private_dir().recursive(true).create(path)?;
    let path = filename(path)?;
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    // SAFETY: GetNamedSecurityInfoW returns one LocalAlloc descriptor.
    // The DACL and its ACEs are borrowed until the guard is dropped.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = Local(descriptor);
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Choose a private Thurn profile directory",
        )
    };
    if acl.is_null() {
        return Err(denied());
    }
    for i in 0..unsafe { (*acl).AceCount } {
        let mut entry = null_mut();
        if unsafe { GetAce(acl, i as u32, &mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // ACCESS_ALLOWED_ACE_TYPE. Only cast after checking the common ACE header.
        if unsafe { (*entry.cast::<ACE_HEADER>()).AceType } != 0 {
            continue;
        }
        let ace = unsafe { &*entry.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = (&raw const ace.SidStart).cast_mut().cast();
        if ace.Mask
            & (FILE_READ_DATA | FILE_WRITE_DATA | FILE_APPEND_DATA | WRITE_DAC | WRITE_OWNER)
            != 0
            && [WinWorldSid, WinBuiltinUsersSid, WinAuthenticatedUserSid]
                .iter()
                .any(|&kind| unsafe { IsWellKnownSid(sid, kind) != 0 })
        {
            return Err(denied());
        }
    }
    Ok(())
}

pub(crate) struct PrivateDir(bool);
pub(crate) fn private_dir() -> PrivateDir {
    PrivateDir(false)
}
impl PrivateDir {
    pub(crate) fn recursive(&mut self, value: bool) -> &mut Self {
        self.0 = value;
        self
    }
    pub(crate) fn create(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() && self.0 {
            return Ok(());
        }
        check_path(path)?;
        if self.0 && path.is_dir() {
            return Ok(());
        }
        if self.0
            && let Some(parent) = path.parent()
        {
            self.create(parent)?;
        }
        let name = filename(path)?;
        let mut sd = std::ptr::null_mut();
        // Protected ACL. The owner and SYSTEM inherit full access on children.
        // SAFETY: the SDDL is static and the descriptor lives through CreateDirectoryW.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)"),
                1,
                &mut sd,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _descriptor = Local(sd);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as _,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        if unsafe { CreateDirectoryW(name.as_ptr(), &attrs) } == 0 {
            let err = io::Error::last_os_error();
            if self.0
                && err.kind() == io::ErrorKind::AlreadyExists
                && attributes(path)?.metadata()?.is_dir()
            {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }
}

pub(crate) struct PrivateTemp(std::path::PathBuf);
impl PrivateTemp {
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn keep(mut self) -> std::path::PathBuf {
        std::mem::take(&mut self.0)
    }
}
impl Drop for PrivateTemp {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
pub(crate) fn temp_dir(parent: &Path, prefix: &str) -> io::Result<PrivateTemp> {
    let path = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
    private_dir().create(&path)?;
    Ok(PrivateTemp(path))
}

pub(crate) struct PrivateFile(OpenOptions);
pub(crate) fn private_file() -> PrivateFile {
    let mut o = OpenOptions::new();
    o.write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    PrivateFile(o)
}
impl PrivateFile {
    pub fn create(&mut self, b: bool) -> &mut Self {
        self.0.create(b);
        self
    }
    pub fn create_new(&mut self, b: bool) -> &mut Self {
        self.0.create_new(b);
        self
    }
    pub fn truncate(&mut self, b: bool) -> &mut Self {
        self.0.truncate(b);
        self
    }
    pub fn append(&mut self, b: bool) -> &mut Self {
        self.0.append(b);
        self
    }
    pub fn read(&mut self, b: bool) -> &mut Self {
        self.0.read(b);
        self
    }
    pub fn open(&self, path: impl AsRef<Path>) -> io::Result<File> {
        check_path(path.as_ref())?;
        regular(self.0.open(path)?)
    }
}

fn regular(f: File) -> io::Result<File> {
    let m = f.metadata()?;
    validate(&m)?;
    if !m.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(f)
}
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    check_path(path)?;
    regular(
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?,
    )
}

pub(crate) fn signal_file(path: &Path) -> io::Result<File> {
    private_file().create(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signals_keep_contents_and_reject_streams() -> io::Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("signal");
        fs::write(&p, b"keep")?;
        signal_file(&p)?;
        assert_eq!(fs::read(p)?, b"keep");
        assert!(signal_file(&d.path().join("signal:extra")).is_err());
        Ok(())
    }
}
