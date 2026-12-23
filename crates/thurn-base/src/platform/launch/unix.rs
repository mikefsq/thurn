use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && crate::platform::permissions::mode(&m) & 0o111 != 0)
        })
}

fn spawn(program: &OsStr, target: &OsStr) -> Result<std::process::Child> {
    Command::new(program)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", program.to_string_lossy()))
}

fn launch(program: &OsStr, target: &OsStr) -> Result<()> {
    let mut child = spawn(program, target)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn open_path(path: &Path) -> Result<()> {
    // An absolute filename cannot be mistaken for a switch or URL.
    launch(OPENER.as_ref(), std::path::absolute(path)?.as_os_str())
}

pub fn open_browser(url: &str) -> Result<()> {
    anyhow::ensure!(
        url.starts_with("https://") || url.starts_with("http://"),
        "Expected a browser URL"
    );
    launch(OPENER.as_ref(), url.as_ref())
}

/// Blocks until the opener is done, to learn whether a program took the address.
pub fn browse(url: &str) -> Result<()> {
    anyhow::ensure!(
        url.starts_with("https://") || url.starts_with("http://"),
        "Expected a browser URL"
    );
    handed_over(OPENER.as_ref(), url.as_ref())
}

fn handed_over(program: &OsStr, target: &OsStr) -> Result<()> {
    let started = std::time::Instant::now();
    let status = spawn(program, target)?.wait()?;
    // xdg-open can live as long as the browser. A late failure is not about this address.
    anyhow::ensure!(
        status.success() || started.elapsed().as_secs() >= 10,
        "No program could open this address."
    );
    Ok(())
}

pub fn configured_command(line: &str) -> Result<std::process::Command> {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(line);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_address_is_an_error() {
        assert!(handed_over("true".as_ref(), "x".as_ref()).is_ok());
        assert!(handed_over("false".as_ref(), "x".as_ref()).is_err());
        assert!(handed_over("/missing/opener".as_ref(), "x".as_ref()).is_err());
        assert!(browse("file:///etc").is_err());
    }

    #[test]
    fn desktop_handler_gets_one_literal_argument() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let handler = dir.path().join("test handler");
        let output = dir.path().join("test handler.out");
        std::fs::write(
            &handler,
            "#!/bin/sh\n[ \"$#\" = 1 ] && printf %s \"$1\" > \"$0.out\"\n",
        )?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o700))?;
        // A fork in another test thread can briefly hold the script's write
        // descriptor. Linux then refuses exec with ETXTBSY. Retry only that.
        let run = |arg: &str| -> Result<std::process::Child> {
            for _ in 0..50 {
                match spawn(handler.as_os_str(), arg.as_ref()) {
                    Err(e) if e.downcast_ref::<std::io::Error>().and_then(|e| e.raw_os_error()) == Some(libc::ETXTBSY) => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    result => return result,
                }
            }
            spawn(handler.as_os_str(), arg.as_ref())
        };
        let arg = "a file & $HOME 日本語.pdf";
        for arg in [arg, "https://example.org/oauth?state=123&scope=one%20two"] {
            assert!(run(arg)?.wait()?.success());
            assert_eq!(std::fs::read_to_string(&output)?, arg);
        }
        assert!(launch(dir.path().join("missing").as_os_str(), arg.as_ref()).is_err());
        assert!(open_browser("--help").is_err());
        Ok(())
    }
}
