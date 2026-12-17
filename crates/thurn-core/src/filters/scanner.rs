//! Scanner selection and standalone clamscan process handling. The caller owns batch limits
//! and decides when a complete message can be recorded as clean.
use super::Detection;
use crate::config::ClamMode;
use crate::platform::launch::which;
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub(super) enum Scanner {
    Daemon(std::cell::RefCell<super::clamd::Session>),
    Standalone(PathBuf),
}

fn standalone(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["--stdout", "--no-summary", "--alert-exceeds-max=yes"]);
    cmd
}

impl Scanner {
    pub(super) fn detect(mode: ClamMode) -> Option<Self> {
        if matches!(mode, ClamMode::Auto | ClamMode::Daemon)
            && let Some(session) = super::clamd::Session::detect()
        {
            return Some(Self::Daemon(session.into()));
        }
        match mode {
            ClamMode::Auto | ClamMode::Console => which("clamscan").map(Self::Standalone),
            _ => None,
        }
    }

    pub(super) fn scan_bytes(
        &self,
        data: &[u8],
        session: &mut Option<ScannerSession>,
    ) -> Result<Option<String>> {
        use std::io::Write;
        if let Self::Daemon(daemon) = self {
            return daemon.borrow_mut().scan(data);
        }
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(data)?;
        self.scan(file.path(), session)
    }

    pub(super) fn scan(
        &self,
        path: &Path,
        session: &mut Option<ScannerSession>,
    ) -> Result<Option<String>> {
        let exe = match self {
            Self::Daemon(daemon) => return daemon.borrow_mut().scan(std::fs::File::open(path)?),
            Self::Standalone(exe) => exe,
        };
        // File lists and verdicts are line-oriented. Never submit a second
        // path through a control character in a filename or temp directory.
        let name = path.to_str().context("Scanner path must be UTF-8")?;
        anyhow::ensure!(!name.contains(['\r', '\n']), "Invalid scanner path");
        if let Some(active) = session {
            return active.scan(path);
        }
        let mut cmd = standalone(exe);
        // Reuse the standalone signature database across files.
        if let Some(list) = stream_name() {
            let active = session.insert(ScannerSession::start(&mut cmd, list)?);
            return active.scan(path);
        }
        scan_once(&mut cmd, path)
    }
}

fn stream_name() -> Option<&'static str> {
    ["/dev/fd/0", "/dev/stdin"]
        .into_iter()
        .find(|p| cfg!(unix) && Path::new(p).exists())
}

/// Windows and Unix hosts without a file descriptor filesystem cannot
/// stream file names to clamscan. Close each temporary file before scanning
/// and submit a bounded list instead of loading signatures for every file.
pub(super) struct FileBatch<'a> {
    exe: &'a Path,
    messages: Vec<(i64, String, Vec<tempfile::TempPath>)>,
}

impl Scanner {
    pub(super) fn file_batch(&self) -> Option<FileBatch<'_>> {
        match self {
            Self::Standalone(exe) if stream_name().is_none() => Some(FileBatch {
                exe,
                messages: vec![],
            }),
            _ => None,
        }
    }
}

impl FileBatch<'_> {
    pub(super) fn push(
        &mut self,
        id: i64,
        hash: &str,
        msg: &mail_parser::Message<'_>,
    ) -> Result<()> {
        use std::io::Write;
        let mut files = vec![];
        for part in msg.attachments() {
            let mut file = tempfile::NamedTempFile::new()?;
            file.write_all(part.contents())?;
            files.push(file.into_temp_path());
        }
        self.messages.push((id, hash.to_owned(), files));
        Ok(())
    }

    pub(super) fn len(&self) -> usize {
        self.messages.len()
    }

    pub(super) fn finish(&mut self) -> Result<Vec<(i64, String, Vec<Detection>)>> {
        use std::io::Write;
        if self.messages.is_empty() {
            return Ok(vec![]);
        }
        let mut list = tempfile::NamedTempFile::new()?;
        for (_, _, paths) in &self.messages {
            for path in paths {
                let name = path.to_str().context("Scanner path must be UTF-8")?;
                anyhow::ensure!(!name.contains(['\r', '\n']), "Invalid scanner path");
                writeln!(list, "{name}")?;
            }
        }
        let list = list.into_temp_path();
        let out = standalone(self.exe)
            .arg("--file-list")
            .arg(&list)
            .stdin(Stdio::null())
            .output()?;
        anyhow::ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "ClamAV scan failed"
        );
        let text = String::from_utf8(out.stdout)?;
        let mut lines = text.lines();
        let mut results = vec![];
        for (id, hash, paths) in self.messages.drain(..) {
            let mut hits = vec![];
            for (index, path) in paths.into_iter().enumerate() {
                let result = lines
                    .next()
                    .and_then(|line| line.strip_prefix(&format!("{}: ", path.display())))
                    .context("Missing or mismatched ClamAV verdict")?;
                if let Some(signature) = verdict(result)? {
                    hits.push(Detection { index, signature });
                }
            }
            results.push((id, hash, hits));
        }
        anyhow::ensure!(
            lines.next().is_none()
                && out.status.success() == results.iter().all(|r| r.2.is_empty()),
            "Inconsistent ClamAV results"
        );
        Ok(results)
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

/// Wait for each verdict before submitting another path to ClamAV.
pub(super) struct ScannerSession {
    child: std::process::Child,
    output: std::sync::mpsc::Receiver<std::io::Result<String>>,
}

impl ScannerSession {
    fn start(cmd: &mut Command, list: &str) -> Result<Self> {
        let mut child = cmd
            .arg(format!("--file-list={list}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting ClamAV scanner")?;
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
    fn batch_file_list_checks_every_verdict() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("scanner");
        std::fs::write(
            &exe,
            r#"#!/bin/sh
echo start >> "$0.starts"
while IFS= read -r path; do echo "$path: OK"; done < "$5"
"#,
        )?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
        let mut batch = FileBatch {
            exe: &exe,
            messages: vec![],
        };
        let msg=mail_parser::MessageParser::default().parse(b"Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: application/octet-stream\n\nfile\n--b--\n").unwrap();
        assert_eq!(msg.attachments().count(), 1);
        batch.push(1, "a", &msg)?;
        batch.push(2, "b", &msg)?;
        assert_eq!(
            batch.finish()?,
            vec![(1, "a".into(), vec![]), (2, "b".into(), vec![])]
        );
        assert_eq!(
            std::fs::read_to_string(exe.with_extension("starts"))?,
            "start\n"
        );
        std::fs::write(
            &exe,
            r#"#!/bin/sh
while IFS= read -r path; do echo "$path: Test FOUND"; done < "$5"
exit 1
"#,
        )?;
        batch.push(1, "a", &msg)?;
        let results = batch.finish()?;
        assert_eq!(
            results[0].2,
            [Detection {
                index: 0,
                signature: "Test".into()
            }]
        );
        std::fs::write(&exe, "#!/bin/sh\necho 'wrong: OK'\n")?;
        batch.push(3, "c", &msg)?;
        assert!(batch.finish().is_err());
        Ok(())
    }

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
        {
            let scanner = Scanner::Standalone(exe.clone());
            std::fs::write(&path, "clean")?;
            assert_eq!(scanner.scan(&path, &mut None)?, None);
            std::fs::write(&path, "infected")?;
            assert_eq!(scanner.scan(&path, &mut None)?.as_deref(), Some("Test"));
            for failure in ["wrong file", "error"] {
                std::fs::write(&path, failure)?;
                assert!(scanner.scan(&path, &mut None).is_err());
            }
        }
        assert!(
            Scanner::Standalone(dir.path().join("absent.exe"))
                .scan(&path, &mut None)
                .is_err()
        );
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
