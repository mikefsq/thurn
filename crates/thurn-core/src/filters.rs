//! Run installed local filters on Maildir files unless disabled in [filters]. Filters
//! record verdicts without modifying messages. Bogofilter trains a separate word list on
//! Junk and previously read mail. Virus scanning uses clamdscan with a running daemon
//! and clamscan otherwise.

use crate::Paths;
use crate::config::{Config, FilterMode};
use crate::store::Store;
use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Limit automatic classification to recent mail to avoid reprocessing the archive.
const RECENT_DAYS: i64 = 60;

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

pub struct Filters {
    bogofilter: Option<PathBuf>,
    /// The flag distinguishes the daemon client from the standalone scanner.
    clam: Option<(PathBuf, bool)>,
    wordlist: PathBuf,
}

impl Filters {
    pub(crate) fn spam_only(cfg: &Config, paths: &Paths) -> Self {
        let bogofilter = (cfg.filters.spam == FilterMode::Auto).then(|| which("bogofilter")).flatten();
        Self { bogofilter, clam: None, wordlist: paths.data_dir.join("bogofilter") }
    }

    pub fn detect(cfg: &Config, paths: &Paths) -> Self {
        let clam = if cfg.filters.virus == FilterMode::Off {
            None
        } else {
            // A clamdscan binary can be installed even when its daemon is offline.
            let daemon = which("clamdscan").filter(|_| {
                [
                    "/run/clamav/clamd.ctl",
                    "/run/clamav/clamd.sock",
                    "/run/clamd.scan/clamd.sock",
                    "/var/run/clamd.scan/clamd.sock",
                ]
                .iter()
                .any(|s| std::os::unix::net::UnixStream::connect(s).is_ok())
            });
            daemon.map(|p| (p, true)).or_else(|| which("clamscan").map(|p| (p, false)))
        };
        Self { clam, ..Self::spam_only(cfg, paths) }
    }

    pub fn has_scanner(&self) -> bool {
        self.clam.is_some()
    }

    pub fn any(&self) -> bool {
        self.bogofilter.is_some() || self.clam.is_some()
    }

    pub fn can_train(&self) -> bool { self.bogofilter.is_some() }

    fn bogo(&self) -> Option<Command> {
        let p = self.bogofilter.as_ref()?;
        let _ = std::fs::create_dir_all(&self.wordlist);
        let mut c = Command::new(p);
        c.arg("-d")
            .arg(&self.wordlist)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Some(c)
    }

    /// Return the Bogofilter class (S, H, or U) and spam probability from 0 to 1.
    pub fn classify(&self, file: &Path) -> Option<(String, f64)> {
        let mut c = self.bogo()?;
        let out = c.arg("-T").arg("-I").arg(file).output().ok()?;
        // Bogofilter uses exit codes 0–2 for classifications and 3 for errors.
        let verdict = match out.status.code()? {
            0 => "S",
            1 => "H",
            2 => "U",
            _ => return None,
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let score = text
            .split_whitespace()
            .filter_map(|w| w.parse::<f64>().ok())
            .next()
            .unwrap_or(f64::NAN);
        Some((verdict.to_string(), score))
    }

    /// Use the previous training class to reverse it when a message changes sides.
    pub fn train(&self, file: &Path, as_spam: bool, before: Option<bool>) -> Result<()> {
        let Some(mut c) = self.bogo() else { return Ok(()) };
        let flag = match (as_spam, before) {
            (true, Some(false)) => "-Ns",
            (false, Some(true)) => "-Sn",
            (true, _) => "-s",
            (false, _) => "-n",
        };
        let out = c.arg(flag).arg("-I").arg(file).output().context("running bogofilter")?;
        anyhow::ensure!(
            out.status.success(),
            "bogofilter {flag}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }
}

/// Wait for each verdict before submitting another path to the standalone scanner.
struct ScannerSession {
    child: std::process::Child,
    output: std::io::BufReader<std::process::ChildStdout>,
}

impl ScannerSession {
    fn start(exe: &Path) -> Result<Self> {
        let mut child = Command::new("stdbuf")
            .arg("-oL")
            .arg(exe)
            .args(["--stdout", "--no-summary", "--alert-exceeds-max=yes", "--file-list=/dev/stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting line-buffered clamscan")?;
        let output = std::io::BufReader::new(child.stdout.take().context("scanner output")?);
        Ok(Self { child, output })
    }

    fn scan(&mut self, path: &Path) -> Result<Option<String>> {
        use std::io::{BufRead, Write};
        writeln!(self.child.stdin.as_mut().context("scanner input")?, "{}", path.display())?;
        let mut line = String::new();
        loop {
            line.clear();
            anyhow::ensure!(self.output.read_line(&mut line)? > 0, "ClamAV stopped without a verdict");
            if let Some(result) = line.trim_end().strip_prefix(&format!("{}: ", path.display())) {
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

fn scan_file(exe: &Path, daemon: bool, path: &Path, session: &mut Option<ScannerSession>) -> Result<Option<String>> {
    if daemon {
        let out = Command::new(exe).args(["--no-summary", "--fdpass"]).arg(path).output()?;
        anyhow::ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "ClamAV scan failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout)?;
        verdict(
            text.trim_end()
                .strip_prefix(&format!("{}: ", path.display()))
                .context("missing scanner verdict")?,
        )
    } else {
        if session.is_none() {
            *session = Some(ScannerSession::start(exe)?);
        }
        session.as_mut().unwrap().scan(path)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum AttachmentAccess {
    Allowed,
    ConfirmUnscanned,
}

pub const UNSCANNED_WARNING: &str = "ClamAV is unavailable. This attachment has not been checked for malware.";

/// Only an explicit scan may submit attachments to ClamAV. Check the
/// verdict for the exact bytes the caller will expose, including after a prompt.
pub fn attachment_access(cfg: &Config, paths: &Paths, store: &Store, raw: &[u8]) -> Result<AttachmentAccess> {
    if cfg.filters.virus == FilterMode::Off { return Ok(AttachmentAccess::Allowed); }
    match store.malware_scan(&crate::store::digest(raw))? {
        Some(None) => Ok(AttachmentAccess::Allowed),
        Some(Some(signature)) => anyhow::bail!("Attachment blocked: {signature}"),
        None if !Filters::detect(cfg, paths).has_scanner() => Ok(AttachmentAccess::ConfirmUnscanned),
        None => anyhow::bail!("Attachments have not been scanned. Scan this message first."),
    }
}

impl Filters {
    pub fn startup_notice(&self, cfg: &Config) -> Option<String> {
        let mut missing = vec![];
        if cfg.filters.virus == FilterMode::Auto && self.clam.is_none() {
            missing.push("ClamAV is unavailable. Opening or saving an unscanned attachment requires confirmation.");
        }
        if cfg.filters.spam == FilterMode::Auto && self.bogofilter.is_none() {
            missing.push("Bogofilter is unavailable. Spam filtering is temporarily disabled.");
        }
        (!missing.is_empty()).then(|| missing.join(" "))
    }

    /// Check a downloaded calendar file before passing it to the desktop or exporting it.
    pub fn check_download(cfg: &Config, paths: &Paths, file: &Path, confirmed_unscanned: bool) -> Result<()> {
        if cfg.filters.virus == FilterMode::Off { return Ok(()); }
        let filters = Self::detect(cfg, paths);
        let Some((exe, daemon)) = filters.clam else {
            anyhow::ensure!(confirmed_unscanned, "{UNSCANNED_WARNING}");
            return Ok(());
        };
        if let Some(signature) = scan_file(&exe, daemon, file, &mut None)? {
            anyhow::bail!("Attachment blocked: {signature}");
        }
        Ok(())
    }

    /// The input to ClamAV is decoded attachment data, never the enclosing email.
    fn scan_parts(&self, store: &Store, id: i64, raw: &[u8], hash: &str,
                  session: &mut Option<ScannerSession>, budget: u64) -> Result<Option<u64>> {
        use std::io::Write;
        let (exe, daemon) = self.clam.as_ref().context("ClamAV is unavailable")?;
        anyhow::ensure!(crate::partial::omitted(raw).is_empty(), "Download the complete message before scanning");
        let msg = mail_parser::MessageParser::default().parse(raw).context("invalid message")?;
        let size = msg.attachments().map(|part| part.contents().len() as u64).sum::<u64>();
        if size > budget { return Ok(None); }

        // Publish a detection immediately, but only publish clean after the
        // last file passes. A later scanner failure must not erase a detection.
        let mut blocked = false;
        for part in msg.attachments() {
            let mut file = tempfile::NamedTempFile::new()?;
            file.write_all(part.contents())?;
            if let Some(signature) = scan_file(exe, *daemon, file.path(), session)? && !blocked {
                store.record_malware_scan(id, hash, Some(&signature))?;
                blocked = true;
            }
        }
        if !blocked {
            store.record_malware_scan(id, hash, None)?;
        }
        Ok(Some(size))
    }

    pub fn scan_batch(&self, store: &Store, first: Option<(i64, Vec<u8>)>, batch_mib: u32) -> Result<usize> {
        let since = jiff::Timestamp::now().as_second() - RECENT_DAYS * 86_400;
        let first_id = first.as_ref().map(|(id, _)| *id);
        let mut session = None;
        let mut remaining = u64::from(batch_mib) << 20;
        let mut done = 0;
        let mut automatic_first = first_id.is_none();
        // Commit the requested verdict before querying or preparing other mail.
        let mut scan = |id, raw: Vec<u8>, hash: String, budget: u64| -> Result<u64> {
            if store.malware_scan(&hash)?.is_some() {
                return Ok(0);
            }
            if let Some(size) = self.scan_parts(store, id, &raw, &hash, &mut session, budget)? {
                done += 1;
                Ok(size)
            } else {
                Ok(0)
            }
        };
        if let Some((id, raw)) = first {
            // A manually supplied message may have been decrypted.
            let hash = crate::store::digest(&raw);
            scan(id, raw, hash, u64::MAX)?;
        }
        if batch_mib > 0 || first_id.is_none() {
            let started = std::time::Instant::now();
            for (id, estimate) in store.pending_malware(since)? {
                if started.elapsed().as_secs() >= 55 || (!automatic_first && remaining == 0) {
                    break;
                }
                if !automatic_first && estimate > remaining {
                    continue;
                }
                if Some(id) == first_id {
                    continue;
                }
                if let Some((raw, hash)) = store.load_for_scan(id)? {
                    let first_auto = std::mem::take(&mut automatic_first);
                    let budget = if first_auto { u64::MAX } else { remaining };
                    let used = scan(id, raw, hash, budget)?;
                    if !first_auto {
                        remaining -= used;
                    }
                    if batch_mib == 0 {
                        break;
                    }
                }
            }
        }
        Ok(done)
    }
}

/// Train from sorted mail, then check up to `limit` new messages. Return the verdict count.
pub fn pass(store: &Store, f: &Filters, limit: usize) -> Result<usize> {
    if f.bogofilter.is_none() {
        return Ok(0);
    }
    let since = jiff::Timestamp::now().as_second() - RECENT_DAYS * 86_400;
    for (id, as_spam, before) in store.to_train(since, limit)? {
        if let Some(path) = store.file_path(id)? {
            match f.train(&path, as_spam, before) {
                Ok(()) => store.save_trained(id, as_spam)?,
                Err(e) => {
                    log::warn!("{e:#}");
                    break;
                }
            }
        }
    }
    let mut classified = 0;
    for (id, _) in store.unfiltered(since, limit)? {
        if let Some(path) = store.file_path(id)?
            && let Some((label, score)) = f.classify(&path)
        {
            store.save_filtered(id, Some((&label, score)), None)?;
            classified += 1;
        }
    }
    Ok(classified)
}

pub(crate) fn spam_finding(score: Option<f64>) -> crate::checks::Finding {
    let mut text = String::from("Bogofilter marked this message as spam.");
    if let Some(score) = score.filter(|s| s.is_finite()) {
        text.push_str(&format!(" Score: {score:.2}"));
    }
    crate::checks::Finding { bogofilter_spam: true, ..crate::checks::finding(2, text) }
}

/// Convert stored filter verdicts into findings for the message report.
pub fn findings(store: &Store, id: i64) -> Result<Vec<crate::checks::Finding>> {
    let mut out = vec![];
    if let Some((spam, score, virus)) = store.filtered(id)? {
        if let Some(sig) = virus {
            out.push(crate::checks::finding(
                3,
                format!("Virus found: {sig} (ClamAV) — don't open the attachments"),
            ));
        }
        if spam.as_deref() == Some("S") {
            out.push(spam_finding(score));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
