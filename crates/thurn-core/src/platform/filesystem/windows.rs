use super::*;
use crate::platform::{permissions, windows::filename};
use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_SAME_DEVICE, ERROR_SHARING_VIOLATION},
    Storage::FileSystem::*,
};

/// # Safety
/// T must be the fixed-size Win32 output structure for class.
unsafe fn info<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut result = T::default();
    // SAFETY: callers provide the matching fixed-size structure for this class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut result).cast(),
            size_of::<T>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

pub(crate) fn handle_id(file: &File) -> io::Result<FileId> {
    // SAFETY: FileIdInfo writes FILE_ID_INFO.
    let id: FILE_ID_INFO = unsafe { info(file, FileIdInfo)? };
    let bytes = id.FileId.Identifier;
    if bytes == [0; 16] {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(FileId {
        volume: id.VolumeSerialNumber,
        node: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        upper: u64::from_le_bytes(bytes[8..].try_into().unwrap()),
    })
}

pub(crate) fn inspect(path: &Path, _: &Metadata) -> io::Result<(FileId, (i64, i64))> {
    let file = permissions::attributes(path)?;
    // SAFETY: FileBasicInfo writes FILE_BASIC_INFO.
    let basic: FILE_BASIC_INFO = unsafe { info(&file, FileBasicInfo)? };
    Ok((
        handle_id(&file)?,
        (
            basic.ChangeTime / 10_000_000,
            (basic.ChangeTime % 10_000_000) * 100,
        ),
    ))
}

pub(crate) fn modified_ns(m: &Metadata) -> i64 {
    (m.last_write_time() as i64 - 116444736000000000).saturating_mul(100)
}

pub(crate) fn directory_lock(dir: &Path, name: &str) -> io::Result<File> {
    permissions::private_file()
        .read(true)
        .create(true)
        .open(dir.join(name))
}

// Windows has no unprivileged directory fsync. Flush the file before
// publication and request write-through on the rename itself. Here verify
// that the directory is still accessible before advancing a journal.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    if !permissions::attributes(dir)?.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(())
}
pub(crate) fn flush_batch(dir: &Path) -> io::Result<()> {
    sync_dir(dir)
}

pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    move_file(from, to, false)
}

pub(crate) fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let _source = permissions::attributes(from)?;
    permissions::check_path(to)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    let (from, to) = (filename(from)?, filename(to)?);
    for delay in [10, 30, 90, 0] {
        // SAFETY: both paths are terminated and live throughout this call.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|e| e as u32) {
            Some(ERROR_NOT_SAME_DEVICE) => return Err(io::ErrorKind::CrossesDevices.into()),
            Some(ERROR_SHARING_VIOLATION) if delay != 0 => {
                std::thread::sleep(std::time::Duration::from_millis(delay))
            }
            _ => return Err(e),
        }
    }
    unreachable!()
}
