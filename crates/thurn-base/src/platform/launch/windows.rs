use crate::platform::windows::{Local, wide};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::{core::w, Win32::UI::{
    Shell::{CommandLineToArgvW, ShellExecuteW},
    WindowsAndMessaging::SW_SHOWNORMAL,
}};

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name).with_extension("exe"))
        .find(|path| path.is_file())
}

fn launch(verb: *const u16, target: &OsStr) -> Result<()> {
    let target = wide(target)?;
    // SAFETY: target is a single, terminated argument. ShellExecuteW owns no caller memory.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb,
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    ensure!(
        result > 32,
        "Windows could not open this item. Check its default application (error {result})."
    );
    Ok(())
}

pub fn open_path(path: &Path) -> Result<()> {
    let path = std::path::absolute(path)?;
    ensure!(path.exists(), "File unavailable");
    launch(w!("open"), path.as_os_str())
}
/// The default application of the file prints it.
pub fn print_path(path: &Path) -> Result<()> { launch(w!("print"), path.as_os_str()) }
pub fn open_browser(url: &str) -> Result<()> {
    ensure!(
        url.starts_with("https://") || url.starts_with("http://"),
        "Expected a browser URL"
    );
    launch(w!("open"), url.as_ref())
}
/// The shell reports a missing program at once.
pub fn browse(url: &str) -> Result<()> { open_browser(url) }

pub fn configured_command(line: &str) -> Result<Command> {
    let line = wide(line.trim().as_ref())?;
    ensure!(line.len() > 1, "Missing program");
    let mut count = 0;
    // SAFETY: the OS returns count terminated strings in a single LocalAlloc block.
    let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    ensure!(!argv.is_null(), "Invalid command");
    let _memory = Local(argv.cast());
    let mut args = unsafe { std::slice::from_raw_parts(argv, count as usize) }
        .iter()
        .map(|&p| unsafe {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            OsString::from_wide(std::slice::from_raw_parts(p, n))
        });
    let exe = PathBuf::from(args.next().context("Missing program")?);
    ensure!(
        exe.extension()
            .is_none_or(|e| e.eq_ignore_ascii_case("exe")),
        "Configure an executable, including any interpreter explicitly"
    );
    let mut cmd = Command::new(exe);
    cmd.args(args);
    Ok(cmd)
}

#[cfg(test)]
#[test]
fn command_arguments_stay_literal() -> Result<()> {
    let mut cmd = configured_command(r#""C:\Program Files\Editor.exe" --wait"#)?;
    cmd.arg("日本語 & 100%.txt");
    assert_eq!(cmd.get_program(), r"C:\Program Files\Editor.exe");
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        ["--wait", "日本語 & 100%.txt"]
    );
    assert!(open_browser("file:///example").is_err());
    Ok(())
}
