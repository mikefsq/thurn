//! Write private rotating logs under the configured state path. THURN_LOG overrides the default
//! info level. Redact addresses, associated names and quoted text by default.

use crate::Paths;
use std::io::{Read, Write};
use std::sync::OnceLock;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Numeric LevelFilter for application log records.
static LEVEL: AtomicUsize = AtomicUsize::new(3);
static REDACT: AtomicBool = AtomicBool::new(true);
/// An explicit THURN_LOG level takes precedence over saved settings.
static FROM_ENV: AtomicBool = AtomicBool::new(false);

fn level_of(name: &str) -> Option<log::LevelFilter> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "trace" => log::LevelFilter::Trace,
        "debug" => log::LevelFilter::Debug,
        "info" => log::LevelFilter::Info,
        "warn" | "warning" => log::LevelFilter::Warn,
        "error" => log::LevelFilter::Error,
        _ => return None,
    })
}

/// Apply logging preferences at startup and when settings change.
pub fn configure(p: &crate::config::LogPrefs) {
    if !FROM_ENV.load(Ordering::Relaxed) {
        let l = p.level.as_deref().and_then(level_of).unwrap_or(log::LevelFilter::Info);
        LEVEL.store(l as usize, Ordering::Relaxed);
    }
    REDACT.store(p.redact(), Ordering::Relaxed);
}

fn level() -> log::LevelFilter {
    match LEVEL.load(Ordering::Relaxed) {
        0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Error,
        2 => log::LevelFilter::Warn,
        3 => log::LevelFilter::Info,
        4 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    }
}

// A private salt keeps request references stable across restarts of this profile.
static LOG_KEY: OnceLock<[u8; 32]> = OnceLock::new();

fn load_key(directory: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let path = directory.join("log-key");
    let mut key = [0; 32];
    match std::fs::File::open(&path) {
        Ok(mut file) => { file.read_exact(&mut key)?; return Ok(key); }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    let mut tmp = tempfile::NamedTempFile::new_in(directory)?;
    tmp.write_all(&key)?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::File::open(path)?.read_exact(&mut key)?;
        }
        Err(e) => return Err(e.error),
    }
    Ok(key)
}

pub(crate) fn request_ref(value: &str) -> String {
    use sha2::{Digest, Sha256};
    if let Some(key) = LOG_KEY.get() {
        let hash = Sha256::new().chain_update(key).chain_update(value).finalize();
        return format!("{:016x}", u64::from_be_bytes(hash[..8].try_into().unwrap()));
    }
    // Also protect diagnostics when file logging is unavailable.
    use std::hash::{BuildHasher, RandomState};
    static PROCESS_KEY: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);
    format!("{:016x}", PROCESS_KEY.hash_one(value))
}

pub(crate) fn mask_urls(text: &str) -> String {
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    while let Some(start) = rest.as_bytes().windows(7).position(|s|
        s.eq_ignore_ascii_case(b"http://") || s.eq_ignore_ascii_case(b"https:/"))
    {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`')).unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches([')', ']', ',', '.', ';', ':']);
        let host = reqwest::Url::parse(url).ok();
        let provider = match host.as_ref().and_then(|u| u.host_str()) {
            Some("graph.microsoft.com") => "Microsoft Graph",
            Some(h) if h == "api.fastmail.com" || h.ends_with(".fastmailusercontent.com") => "Fastmail",
            _ => "HTTP",
        };
        out.push_str(&format!("[{provider} request {}]", request_ref(url)));
        rest = &rest[url.len()..];
    }
    out.push_str(rest);
    out
}

/// Mask addresses, preceding display names and curly-quoted subjects or event titles in log
/// output.
pub fn redact(line: &str) -> String {
    let line = mask_urls(line);
    let c: Vec<char> = line.chars().collect();
    let local = |x: char| x.is_alphanumeric() || "._%+-'".contains(x);
    let host = |x: char| x.is_alphanumeric() || ".-".contains(x);
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] == '“'
            && let Some(end) = c[i + 1..].iter().position(|x| *x == '”')
        {
            out.push_str("“***”");
            i += end + 2;
            continue;
        }
        if c[i] == '@' {
            let start = out.chars().rev().take_while(|x| local(*x)).count();
            let mut end = i + 1;
            while end < c.len() && host(c[end]) {
                end += 1;
            }
            let domain: String = c[i + 1..end].iter().collect();
            let domain = domain.trim_end_matches(['.', '-']);
            if start > 0 && domain.contains('.') {
                for _ in 0..start {
                    out.pop();
                }
                out.push_str("***");
                i += 1 + domain.chars().count();
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    // Address redaction leaves the preceding display name intact until this pass.
    let mut done = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(at) = rest.find(" <***>") {
        let before = &rest[..at];
        let mut cut = before.len();
        for w in before.rsplit(' ') {
            let w2 = w.trim_start_matches(['"', '(', '[']);
            if w2.chars().next().is_some_and(|x| x.is_uppercase()) && cut >= w.len() {
                cut -= w.len();
                cut = cut.saturating_sub(1);
            } else {
                break;
            }
        }
        if cut < before.len() {
            let keep = &before[..cut];
            done.push_str(keep);
            if !keep.is_empty() {
                done.push(' ');
            }
            done.push_str("***");
        } else {
            done.push_str(before);
        }
        done.push_str(" <***>");
        rest = &rest[at + " <***>".len()..];
    }
    done.push_str(rest);
    done
}

const MAX: u64 = 10 * 1024 * 1024;

struct FileLog {
    out: Mutex<(std::fs::File, u64)>,
    accounts: Mutex<Vec<String>>,
    path: PathBuf,
}

/// Account numbers follow config order. Accounts added during a run get the next number.
fn record_text(message: String, account: Option<&str>, private: bool, accounts: &Mutex<Vec<String>>) -> String {
    if !private {
        return match account {
            Some(name) => format!("{name}: {message}"),
            None => message,
        };
    }
    let text = redact(&message);
    let Some(name) = account else { return text };
    let mut names = accounts.lock().unwrap_or_else(|e| e.into_inner());
    let index = names.iter().position(|n| n == name).unwrap_or_else(|| {
        names.push(name.to_owned());
        names.len() - 1
    });
    format!("account {}: {text}", index + 1)
}

fn open(path: &PathBuf) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

impl log::Log for FileLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        // Limit dependency noise even when application debug logging is enabled.
        let limit = if m.target().starts_with("thurn") { level() } else { level().min(log::LevelFilter::Warn) };
        m.level() <= limit
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let account = r.key_values().get(log::kv::Key::from_str("account")).and_then(|v| v.to_borrowed_str());
        let text = record_text(r.args().to_string(), account, REDACT.load(Ordering::Relaxed), &self.accounts);
        let line = format!("{} {:<5} {}: {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), r.level(), r.target(), text);
        let Ok(mut g) = self.out.lock() else { return };
        if g.1 + line.len() as u64 > MAX {
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
            if let Ok(f) = open(&self.path) {
                *g = (f, 0);
            }
        }
        if g.0.write_all(line.as_bytes()).is_ok() {
            g.1 += line.len() as u64;
        }
    }

    fn flush(&self) {
        if let Ok(mut g) = self.out.lock() {
            let _ = g.0.flush();
        }
    }
}

/// Initialize file logging once per process and return the log path.
pub fn init(paths: &Paths) -> std::io::Result<PathBuf> {
    let path = paths.log();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if let Some(dir) = path.parent() && let Ok(key) = load_key(dir) {
        let _ = LOG_KEY.set(key);
    }
    let f = open(&path)?;
    let size = f.metadata()?.len();
    // Read existing preferences directly because loading the config normally creates a starter file.
    #[derive(serde::Deserialize)]
    struct NamedAccount {
        #[serde(alias = "id")]
        name: String,
    }
    #[derive(serde::Deserialize, Default)]
    struct Only {
        #[serde(default)]
        logging: crate::config::LogPrefs,
        #[serde(default)]
        account: Vec<NamedAccount>,
    }
    let prefs = std::fs::read_to_string(&paths.config_file).ok().and_then(|t| toml::from_str::<Only>(&t).ok()).unwrap_or_default();
    configure(&prefs.logging);
    if let Some(l) = crate::env("LOG").and_then(|v| v.into_string().ok()).as_deref().and_then(level_of) {
        LEVEL.store(l as usize, Ordering::Relaxed);
        FROM_ENV.store(true, Ordering::Relaxed);
    }
    let names = prefs.account.into_iter().map(|a| a.name).collect();
    let logger = FileLog { out: Mutex::new((f, size)), accounts: Mutex::new(names), path: path.clone() };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(log::LevelFilter::Trace);
        // Record panics before chaining the default hook because the TUI hides stderr.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let bt = std::backtrace::Backtrace::force_capture();
            log::error!(target: "thurn::panic", "{info}\n{bt}");
            log::logger().flush();
            previous(info);
        }));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn account_numbers_apply_only_to_the_log_context() {
        let accounts = std::sync::Mutex::new(vec!["Personal mailbox".to_owned(), "me@example.org".to_owned()]);
        let text = |account, private| super::record_text("reply to Alice Smith <me@example.org> about “Travel”".into(), account, private, &accounts);
        assert_eq!(text(Some("me@example.org"), true), "account 2: reply to *** <***> about “***”");
        assert!(text(Some("Personal mailbox"), true).starts_with("account 1: "));
        assert!(text(Some("new"), true).starts_with("account 3: "));
        assert!(text(Some("new"), true).starts_with("account 3: "));
        assert_eq!(text(None, true), "reply to *** <***> about “***”");
        assert_eq!(text(Some("me@example.org"), false), "me@example.org: reply to Alice Smith <me@example.org> about “Travel”");
    }

    #[test]
    fn private_request_refs_hide_paths_and_are_repeatable() {
        let url = "https://name:secret@graph.microsoft.com/v1.0/me/messages/private-id/$value?token=private";
        let left = redact(&format!("download: GET {url}: timeout for url ({url})"));
        let reference = format!("[Microsoft Graph request {}]", super::request_ref(url));
        assert_eq!(left.matches(&reference).count(), 2);
        for private in ["secret", "private", "name:", "https://"] { assert!(!left.contains(private)); }
        assert_ne!(super::mask_urls(url), super::mask_urls(&format!("{url}2")));
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(super::load_key(dir.path()).unwrap(), super::load_key(dir.path()).unwrap());
    }

    #[test]
    fn hides_people() {
        assert_eq!(redact("rule Bills: “Invoice 42 from ACME”: move to Bills"), "rule Bills: “***”: move to Bills");
        assert_eq!(redact("sent to bob.smith+x@mail.example.com from Alice Smith <alice@example.org>"), "sent to *** from *** <***>");
        assert_eq!(redact("work: imap.example.com:993 connected"), "work: imap.example.com:993 connected");
        assert_eq!(redact("user@localhost"), "user@localhost");
    }
}
