//! All ClamAV subprocess and verdict handling. The caller owns batch limits
//! and decides when a complete message can be recorded as clean.
use crate::platform::launch::which;
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) enum Scanner {
    Daemon(PathBuf),
    Standalone(PathBuf),
}

fn standalone(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["--stdout", "--no-summary", "--alert-exceeds-max=yes"]);
    cmd
}

// A configured daemon may be unreachable. Bound the probe even if the
// client stalls during connection, and always reap the probe process.
fn daemon_ready(exe: &Path) -> bool {
    let Ok(mut probe) = Command::new(exe)
        .arg("--ping=1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let start = Instant::now();
    loop {
        match probe.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < Duration::from_millis(500) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = probe.kill();
                let _ = probe.wait();
                return false;
            }
        }
    }
}

impl Scanner {
    pub(super) fn detect() -> Option<Self> {
        // Let the installed client resolve its own clamd configuration.
        if let Some(exe) = which("clamdscan").filter(|p| daemon_ready(p)) {
            return Some(Self::Daemon(exe));
        }
        which("clamscan").map(Self::Standalone)
    }

    pub(super) fn scan(
        &self,
        path: &Path,
        session: &mut Option<ScannerSession>,
    ) -> Result<Option<String>> {
        // File lists and verdicts are line-oriented. Never submit a second
        // path through a control character in a filename or temp directory.
        let name = path.to_str().context("Scanner path must be UTF-8")?;
        anyhow::ensure!(!name.contains(['\r', '\n']), "Invalid scanner path");
        let mut cmd = match self {
            Self::Daemon(exe) => {
                let mut cmd = Command::new(exe);
                cmd.arg("--no-summary");
                #[cfg(unix)]
                cmd.arg("--fdpass");
                cmd
            }
            Self::Standalone(exe) => {
                // clamscan needs a filename for --file-list. Reuse its loaded
                // signatures when the system exposes a pathname for stdin.
                if let Some(active) = session {
                    return active.scan(path);
                }
                #[cfg(unix)]
                if let Some(list) = ["/dev/fd/0", "/dev/stdin"]
                    .into_iter()
                    .find(|p| Path::new(p).exists())
                {
                    let active = session.insert(ScannerSession::start(exe, list)?);
                    return active.scan(path);
                }
                standalone(exe)
            }
        };
        scan_once(&mut cmd, path)
    }
}

fn scan_once(cmd: &mut Command, path: &Path) -> Result<Option<String>> {
    let path = std::path::absolute(path)?;
    let out = cmd.arg(&path).stdin(Stdio::null()).output()?;
    anyhow::ensure!(
        matches!(out.status.code(), Some(0 | 1)),
        "ClamAV scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    let result = text
        .trim_end()
        .strip_prefix(&format!("{}: ", path.display()))
        .context("missing scanner verdict")?;
    let detection = verdict(result)?;
    anyhow::ensure!(
        out.status.success() == detection.is_none(),
        "Inconsistent ClamAV verdict"
    );
    Ok(detection)
}

/// Wait for each verdict before submitting another path to the standalone scanner.
pub(super) struct ScannerSession {
    child: std::process::Child,
    output: std::sync::mpsc::Receiver<std::io::Result<String>>,
}

impl ScannerSession {
    #[cfg(unix)]
    fn start(exe: &Path, list: &str) -> Result<Self> {
        let mut child = standalone(exe)
            .arg(format!("--file-list={list}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting clamscan")?;
        // A scanner that buffers its output until EOF must not leave the
        // caller and the child waiting for each other indefinitely.
        use std::io::BufRead;
        let reader = std::io::BufReader::new(child.stdout.take().context("scanner output")?);
        let (tx, output) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, output })
    }

    fn scan(&mut self, path: &Path) -> Result<Option<String>> {
        use std::io::Write;
        writeln!(
            self.child.stdin.as_mut().context("scanner input")?,
            "{}",
            path.display()
        )?;
        loop {
            let line = self
                .output
                .recv_timeout(Duration::from_secs(120))
                .context("ClamAV did not return a verdict")??;
            if let Some(result) = line
                .trim_end()
                .strip_prefix(&format!("{}: ", path.display()))
            {
                return verdict(result);
            }
            anyhow::ensure!(
                !line.starts_with("ERROR") && !line.starts_with("WARNING"),
                "ClamAV: {}",
                line.trim()
            );
        }
    }
}

impl Drop for ScannerSession {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn verdict(result: &str) -> Result<Option<String>> {
    if result == "OK" || result == "Empty file" {
        return Ok(None);
    }
    Ok(Some(
        result
            .strip_suffix(" FOUND")
            .with_context(|| format!("ClamAV returned no clean verdict: {result}"))?
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn standalone_fallback_requires_a_matching_file_and_exit_code() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample file");
        let run =
            |script: &str| scan_once(Command::new("sh").args(["-c", script, "scanner"]), &path);
        assert_eq!(run(r#"echo "$1: OK""#)?, None);
        assert_eq!(
            run(r#"echo "$1: Test FOUND"; exit 1"#)?.as_deref(),
            Some("Test")
        );
        assert!(run(r#"echo "wrong: OK""#).is_err());
        assert!(run(r#"echo "$1: OK"; exit 2"#).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run by scripts/windows-build.sh with an isolated filter executable"]
    fn windows_filter_processes() -> Result<()> {
        let exe = PathBuf::from(std::env::var_os("THURN_TEST_FILTER").unwrap());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample & file");
        for scanner in [Scanner::Standalone(exe.clone()), Scanner::Daemon(exe.clone())] {
            std::fs::write(&path, "clean")?;
            assert_eq!(scanner.scan(&path, &mut None)?, None);
            std::fs::write(&path, "infected")?;
            assert_eq!(scanner.scan(&path, &mut None)?.as_deref(), Some("Test"));
            for failure in ["wrong file", "error"] {
                std::fs::write(&path, failure)?;
                assert!(scanner.scan(&path, &mut None).is_err());
            }
        }
        assert!(Scanner::Standalone(dir.path().join("absent.exe")).scan(&path, &mut None).is_err());
        let filters = super::super::Filters {
            bogofilter: Some(exe),
            clam: None,
            wordlist: dir.path().join("word list"),
        };
        assert_eq!(filters.classify(&path), Some(("H".to_string(), 0.05)));
        filters.train(&path, false, Some(true))?;
        Ok(())
    }

    #[test]
    fn scanner_requires_an_explicit_verdict() {
        assert_eq!(verdict("OK").unwrap(), None);
        assert_eq!(
            verdict("Eicar-Test-Signature FOUND").unwrap().as_deref(),
            Some("Eicar-Test-Signature")
        );
        assert!(verdict("Permission denied ERROR").is_err());
        assert!(verdict("").is_err());
    }
}
