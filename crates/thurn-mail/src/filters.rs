//! Run installed local filters on Maildir files unless disabled in [filters]. Filters
//! record verdicts without modifying messages. Bogofilter trains a separate word list on
//! Junk and previously read mail. Only the daemon may scan mail on arrival.

mod clamd;
mod scanner;

pub(crate) use crate::model::checks::Detection;
use thurn_render::mime;
use crate::Paths;
use crate::platform::launch::which;
use scanner::{MessageVerdict, Scanner, ScannerSession};
use crate::config::{ClamMode, Config, FilterMode};
use crate::store::Store;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Limit automatic classification to recent mail to avoid reprocessing the archive.
const RECENT_DAYS: i64 = 60;

pub struct Filters {
    bogofilter: Option<PathBuf>,
    clam: Option<Scanner>,
    wordlist: PathBuf,
}

impl Filters {
    #[cfg(all(test, unix))]
    pub(crate) fn stub(dir: &Path) -> Self {
        Self { bogofilter: Some(dir.join("stub")), clam: None, wordlist: dir.join("words") }
    }

    /// Marking junk only needs the classifier. Avoid probing ClamAV on the UI thread.
    pub fn spam_only(cfg: &Config, paths: &Paths) -> Self {
        let bogofilter = (cfg.filters.spam == FilterMode::Auto).then(|| which("bogofilter")).flatten();
        Self { bogofilter, clam: None, wordlist: paths.data_dir.join("bogofilter") }
    }

    pub fn detect(cfg: &Config, paths: &Paths) -> Self {
        let clam = Scanner::detect(cfg.filters.virus);
        Self { clam, ..Self::spam_only(cfg, paths) }
    }

    pub fn daemon_available() -> bool {
        Scanner::detect(ClamMode::Daemon).is_some()
    }

    pub fn has_scanner(&self) -> bool {
        self.clam.is_some()
    }

    pub fn any(&self) -> bool {
        self.bogofilter.is_some() || self.clam.is_some()
    }

    pub fn can_train(&self) -> bool { self.bogofilter.is_some() }

    /// True if the verdict was saved but the external trainer failed and must retry.
    pub fn mark_spam_verdict(&self, store: &Store, id: i64, spam: bool) -> Result<bool> {
        store.record_spam_verdict(id, spam)?;
        self.train_message(store, id, spam)
    }

    pub(crate) fn train_message(&self, store: &Store, id: i64, spam: bool) -> Result<bool> {
        if !self.can_train() { return Ok(false); }
        store.train_message(id, spam, |file, spam, before| self.train(file, spam, before))
    }

    fn bogo(&self) -> Option<Command> {
        let p = self.bogofilter.as_ref()?;
        let _ = crate::platform::permissions::private_dir().recursive(true).create(&self.wordlist);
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

#[derive(Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum AttachmentAccess {
    Allowed,
    ConfirmUnscanned,
}

pub fn malware_warning(store: &Store, id: i64, digest: Option<&str>, signature: &str,
                       items: &[crate::attachments::Attachment]) -> String {
    let hits = store.malware_detections(id, digest).unwrap_or_default();
    let mut text = String::from("All attachments blocked. ");
    if hits.is_empty() {
        // Older results identify only the signature. Never guess which part matched.
        return format!("{text}ClamAV detected {signature}.");
    }
    for (n, hit) in hits.iter().enumerate() {
        if n != 0 { text.push(' '); }
        let number = hit.index.saturating_add(1);
        let file = items.iter().find(|a| a.index == hit.index)
            .map(|a| format!("“{}” (attachment {number})", a.name))
            .unwrap_or_else(|| format!("attachment {number}"));
        text.push_str(&format!("ClamAV detected {} in {file}.", hit.signature));
    }
    text
}

pub const UNSCANNED_WARNING: &str = "ClamAV is unavailable. This attachment has not been checked for malware.";

/// Opening or saving never starts a scan. Check the
/// verdict for the exact bytes the caller will expose, including after a prompt.
pub fn attachment_access(cfg: &Config, paths: &Paths, store: &Store, raw: &[u8]) -> Result<AttachmentAccess> {
    attachment_access_with(cfg, store, raw, || Filters::detect(cfg, paths).has_scanner())
}

/// A drag cannot prompt. Its caller can skip scanner discovery and refuse unscanned bytes.
pub fn attachment_access_with(cfg: &Config, store: &Store, raw: &[u8], available: impl FnOnce() -> bool) -> Result<AttachmentAccess> {
    if cfg.filters.virus == ClamMode::Off { return Ok(AttachmentAccess::Allowed); }
    match store.malware_scan(&crate::store::digest(raw))? {
        Some(None) => Ok(AttachmentAccess::Allowed),
        Some(Some(signature)) => anyhow::bail!("Attachment blocked: {signature}"),
        None if !available() => Ok(AttachmentAccess::ConfirmUnscanned),
        None => anyhow::bail!("Attachments have not been scanned. Scan this message first."),
    }
}

/// A message batch prioritizes one explicit selection. Folder and account
/// scans have no batch limit and only visit complete, indexed local mail.
pub enum ScanScope<'a> {
    Message { id: i64, file: Option<&'a [u8]>, count: usize },
    Pending(usize),
    Folder(i64),
    Account(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectedScan { Clean, Blocked, Failed, AlreadyScanned }

#[derive(Clone, Copy, Default, Debug)]
pub struct ScanProgress {
    /// A console batch can report other work before the selected verdict is available.
    pub selected: Option<SelectedScan>,
    pub scanned: usize,
    /// A message with a detection and an unchecked sibling is both blocked and failed.
    pub blocked: usize,
    pub failed: usize,
    pub skipped: usize,
    /// A snapshot for whole folders/accounts. Batches can run out of work early.
    pub total: Option<usize>,
}

#[derive(Default)]
struct ScanRun<'a> {
    selected: Option<i64>,
    stream: Option<ScannerSession>,
    files: Option<scanner::FileBatch<'a>>,
    state: ScanProgress,
}

impl ScanRun<'_> {
    fn record(&mut self, id: i64, message: &MessageVerdict) {
        if self.selected == Some(id) {
            self.state.selected = Some(if !message.hits.is_empty() { SelectedScan::Blocked }
                else if message.failed { SelectedScan::Failed } else { SelectedScan::Clean });
        }
        self.state.failed += usize::from(message.failed);
        self.state.scanned += usize::from(!message.failed);
        self.state.blocked += usize::from(!message.hits.is_empty());
    }

    fn report(&mut self, store: &Store, finish: bool, progress: &mut impl FnMut(ScanProgress)) -> Result<()> {
        if let Some(files) = &mut self.files {
            if !finish && files.len() < 200 {
                if files.len() == 0 { progress(self.state); }
                return Ok(());
            }
            for (id, hash, message) in files.finish()? {
                if !message.failed || !message.hits.is_empty() {
                    store.record_detections(id, &hash, &message.hits)?;
                }
                self.record(id, &message);
                progress(self.state);
            }
        } else if !finish {
            progress(self.state);
        }
        Ok(())
    }
}

impl Filters {
    pub fn startup_notice(&self, cfg: &Config) -> Option<String> {
        let mut missing = vec![];
        if self.clam.is_none() {
            match cfg.filters.virus {
                ClamMode::Off => {}
                ClamMode::Auto => missing.push("ClamAV is enabled but neither the daemon nor clamscan is available."),
                ClamMode::Daemon => missing.push("ClamAV is in daemon mode but clamd is unavailable. Check the daemon and its socket settings."),
                ClamMode::Console => missing.push("ClamAV is in console mode but clamscan is unavailable."),
            }
        }
        if cfg.filters.spam == FilterMode::Auto && self.bogofilter.is_none() {
            missing.push("Bogofilter is unavailable. Spam filtering is temporarily disabled.");
        }
        (!missing.is_empty()).then(|| missing.join(" "))
    }

    /// Check a downloaded calendar file before passing it to the desktop or exporting it.
    pub fn check_download(cfg: &Config, paths: &Paths, file: &Path, confirmed_unscanned: bool) -> Result<()> {
        if cfg.filters.virus == ClamMode::Off { return Ok(()); }
        let filters = Self::detect(cfg, paths);
        let Some(scanner) = filters.clam else {
            anyhow::ensure!(confirmed_unscanned, "{UNSCANNED_WARNING}");
            return Ok(());
        };
        if let Some(signature) = scanner.scan(file)? {
            anyhow::bail!("Attachment blocked: {signature}");
        }
        Ok(())
    }

    /// The input to ClamAV is decoded attachment data, never the enclosing email.
    fn scan_parts(&self, store: &Store, id: i64, raw: &[u8], hash: &str,
                  run: &mut ScanRun<'_>) -> Result<bool> {
        let scanner = self.clam.as_ref().context("ClamAV is unavailable")?;
        let Some(msg) = mail_parser::MessageParser::default().parse(raw)
            .filter(|_| crate::partial::omitted(raw).is_empty()) else {
            if run.selected == Some(id) { run.state.selected = Some(SelectedScan::Failed); }
            run.state.failed += 1;
            return Ok(true);
        };
        if mime::attachments(&msg).next().is_none() { return Ok(false); }
        if let Some(files) = &mut run.files {
            files.push(id, hash, &msg)?;
            return Ok(true);
        }
        let mut message = MessageVerdict { failed: mime::incomplete(&msg), ..Default::default() };
        // Block on the first hit. Keep checking siblings after a hit or file error.
        let result = mime::attachments(&msg).enumerate().try_for_each(|(index, part)| -> Result<()> {
            message.failed |= mime::damaged(&part);
            let first = message.hits.is_empty();
            message.add(index, scanner.scan_bytes(&mime::contents(&part), &mut run.stream)?);
            if first && !message.hits.is_empty() {
                store.record_detections(id, hash, &message.hits)?;
            }
            Ok(())
        });
        // Preserve further hits even if the scanner subsequently went offline.
        if message.hits.len() > 1 { store.record_detections(id, hash, &message.hits)?; }
        result?;
        if !message.failed && message.hits.is_empty() { store.record_detections(id, hash, &[])?; }
        run.record(id, &message);
        Ok(true)
    }

    /// A local read error consumes one batch slot. Database errors stop the job.
    fn scan_cached(&self, store: &Store, id: i64, force: bool, run: &mut ScanRun<'_>) -> Result<bool> {
        let (raw, hash) = match store.load_for_scan(id) {
            Ok(Some(body)) => body,
            Ok(None) => return Ok(false),
            Err(e) if e.is::<std::io::Error>() => {
                run.state.failed += 1;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        if force {
            store.begin_malware_rescan(&hash)?;
        } else if store.malware_scan(&hash)?.is_some() {
            return Ok(false);
        }
        self.scan_parts(store, id, &raw, &hash, run)
    }

    /// Check the selected message before doing any other work. A message
    /// rescan forces only that verdict. The remainder always skips known mail.
    pub fn scan(&self, store: &Store, scope: ScanScope<'_>, rescan: bool,
                stop: &std::sync::atomic::AtomicBool, mut progress: impl FnMut(ScanProgress)) -> Result<ScanProgress> {
        use std::sync::atomic::Ordering;
        if !matches!(scope, ScanScope::Message { .. }) {
            anyhow::ensure!(self.has_scanner(), "ClamAV is unavailable or disabled");
        }
        let mut run = ScanRun { files: self.clam.as_ref().and_then(Scanner::file_batch), ..Default::default() };
        let mut folder = None;
        let mut account = None;
        let mut limit = usize::MAX;
        match scope {
            ScanScope::Folder(id) => folder = Some(id),
            ScanScope::Account(name) => account = Some(name),
            ScanScope::Pending(count) => limit = count,
            ScanScope::Message { id, file, count } => {
                run.selected = Some(id);
                limit = count.saturating_sub(1);
                let local;
                let raw = if let Some(file) = file {
                    file
                } else {
                    local = store.load_complete_body(id)?.context("Download the complete message before scanning")?;
                    &local
                };
                let opened = crate::crypto::open_quiet(raw);
                anyhow::ensure!(!opened.report.locked && opened.report.decrypt_error.is_none(), "Unlock the message before scanning");
                let shown = opened.display.as_deref().unwrap_or(raw);
                let hash = crate::store::digest(shown);
                if rescan { store.begin_malware_rescan(&hash)?; }
                if rescan || store.malware_scan(&hash)?.is_none() {
                    anyhow::ensure!(self.scan_parts(store, id, shown, &hash, &mut run)?, "This message has no attachments");
                } else {
                    run.state.selected = Some(SelectedScan::AlreadyScanned);
                    run.state.skipped = 1;
                }
                run.report(store, false, &mut progress)?;
            }
        }
        let full = folder.is_some() || account.is_some();
        let force = full && rescan;
        if full {
            run.state.total = Some(store.scan_count(folder, account, force)?);
            progress(run.state);
        }
        let mut cursor = (i64::MAX, i64::MAX);
        while limit > 0 && !stop.load(Ordering::Acquire) {
            let page = store.scan_candidates(folder, account, force, cursor)?;
            if page.is_empty() { break; }
            for (received, id) in page {
                if limit == 0 || stop.load(Ordering::Acquire) { break; }
                cursor = (received, id);
                if run.selected == Some(id) { continue; }
                if self.scan_cached(store, id, force, &mut run)? {
                    limit -= 1;
                } else {
                    run.state.skipped += 1;
                }
                run.report(store, false, &mut progress)?;
            }
        }
        if !stop.load(Ordering::Acquire) { run.report(store, true, &mut progress)?; }
        Ok(run.state)
    }
}

/// The sync worker never falls back to loading the standalone signature
/// database. Reuse a daemon selection during a burst and back off on failure.
pub(crate) fn scan_incoming(paths: &Paths, rx: std::sync::mpsc::Receiver<i64>, stop: &std::sync::atomic::AtomicBool, events: crate::sync::EventSender) {
    use std::time::{Duration, Instant};
    use crate::sync::Event;
    let mut next_probe = Instant::now();
    while let Ok(id) = rx.recv() {
        if stop.load(std::sync::atomic::Ordering::Acquire) { break; }
        if Instant::now() < next_probe { continue; }
        let Some(clam) = Scanner::detect(ClamMode::Daemon) else {
            next_probe = Instant::now() + Duration::from_secs(15);
            continue;
        };
        let filters = Filters { clam: Some(clam), bogofilter: None, wordlist: paths.data_dir.join("bogofilter") };
        let result = (|| -> Result<()> {
            let db = Store::open(paths)?;
            let mut run = ScanRun::default();
            let mut current = id;
            let mut reported = 0;
            let mut last = Instant::now();
            loop {
                if stop.load(std::sync::atomic::Ordering::Acquire) { break; }
                let blocked = run.state.blocked;
                if filters.scan_cached(&db, current, false, &mut run)? {
                    let scanned = run.state.scanned;
                    if run.state.blocked != blocked {
                        let _ = events.send(Event::Error("ClamAV: Blocked an incoming attachment.".into()));
                    }
                    if scanned > 1 && last.elapsed() >= Duration::from_secs(3) {
                        let _ = events.send(Event::Status(format!("ClamAV: incoming mail · {scanned} messages scanned")));
                        reported = scanned;
                        last = Instant::now();
                    }
                }
                // Release the scanner and database connection between deliveries.
                let Ok(id) = rx.recv_timeout(Duration::from_secs(5)) else { break };
                current = id;
            }
            let scanned = run.state.scanned;
            if run.state.failed > 0 {
                let _ = events.send(Event::Error(format!("ClamAV: incoming mail · {} failed to scan. Retry manually.", run.state.failed)));
            }
            if scanned == 1 && reported == 0 {
                let _ = events.send(Event::Status("ClamAV: incoming mail · 1 message scanned".into()));
            } else if scanned > reported {
                let _ = events.send(Event::Status(format!("ClamAV: incoming mail · {scanned} messages scanned")));
            }
            Ok(())
        })();
        if let Err(e) = result {
            log::warn!("Incoming attachment scan failed: {e:#}");
            let _ = events.send(Event::Error("ClamAV: Incoming scan interrupted. Unchecked attachments can be scanned manually.".into()));
            next_probe = Instant::now() + Duration::from_secs(15);
        }
    }
}

/// Train from sorted mail, then check up to `limit` new messages. Return the verdict count.
pub fn pass(store: &Store, f: &Filters, limit: usize) -> Result<usize> {
    if f.bogofilter.is_none() {
        return Ok(0);
    }
    let since = jiff::Timestamp::now().as_second() - RECENT_DAYS * 86_400;
    for (id, as_spam, _) in store.to_train(since, limit)? {
        f.train_message(store, id, as_spam)?;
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

/// Convert stored filter verdicts into findings for the message report.
pub fn findings(store: &Store, id: i64, mode: ClamMode, msg: Option<&mail_parser::Message>) -> Result<Vec<crate::checks::Finding>> {
    let mut out = vec![];
    if let Some((spam, score, virus)) = store.filtered(id)? {
        if mode != ClamMode::Off && let Some(sig) = virus {
            let items = msg.map(|m| crate::attachments::list_parsed(m, m.raw())).unwrap_or_default();
            let warning = malware_warning(store, id, None, &sig, &items);
            out.push(crate::checks::finding(3, format!("Virus found: {warning}")));
        }
        if spam.as_deref() == Some("S") {
            out.push(crate::model::checks::spam_finding(score));
        }
    }
    Ok(out)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod training_tests;
