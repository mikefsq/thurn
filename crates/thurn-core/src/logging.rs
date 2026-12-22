//! Write private rotating logs under the configured state path. THURN_LOG overrides the default
//! info level. Credential protection remains active when personal details are enabled.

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

use crate::platform::permissions::private_log_file;

fn load_key(directory: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let path = directory.join("log-key");
    let mut key = [0; 32];
    let read = || crate::platform::permissions::open_regular(&path).and_then(private_log_file);
    match read() {
        Ok(mut file) => { file.read_exact(&mut key)?; return Ok(key); }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    crate::platform::random::fill(&mut key)?;
    match crate::platform::filesystem::publish_new(directory, &path, &key) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read()?.read_exact(&mut key)?;
        }
        Err(e) => return Err(e),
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

fn mask_urls(text: &str) -> String {
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    while let Some(start) = rest.as_bytes().windows(7).position(|s|
        s.eq_ignore_ascii_case(b"http://") || s.eq_ignore_ascii_case(b"https:/"))
    {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"')).unwrap_or(rest.len());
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

// Keep one physical line per record. Drop the rest of a diagnostic at a
// credential field: quoted values, commands and cookies may contain spaces.
pub(crate) fn diagnostic(text: &str) -> String {
    if text.len() > 16 * 1024 {
        return format!("[oversized diagnostic {}]", request_ref(text));
    }
    let text = text.replace(|c: char| c.is_control() || matches!(c,
        '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'), " ");
    let text = mask_urls(&text);
    // Parser errors can include a complete source line or an IMAP byte dump.
    let mut end = text.len();
    for marker in ["TOML parse error", "input: ["] {
        if let Some(pos) = text.find(marker) {
            end = end.min(pos + marker.len());
        }
    }
    let lower = text[..end].to_ascii_lowercase();
    let separator = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-');
    let mut rest = lower.as_str();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(separator);
        let (word, tail) = rest.split_at(rest.find(separator).unwrap_or(rest.len()));
        rest = tail;
        let key = word.trim_start_matches('-');
        let sensitive = match key {
            "bearer" | "basic" | "xoauth2" | "oauthbearer" | "authenticate" =>
                tail.starts_with([' ', ':', '=']),
            "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
            | "x-api-key" | "api_key" | "apikey" | "api-key" | "password" | "password_cmd"
            | "password-cmd" | "passwd" | "token" | "token_cmd" | "token-cmd" | "secret"
            | "access_token" | "refresh_token" | "id_token" | "client_secret" | "client-secret"
            | "access-token" | "refresh-token" | "code_verifier" | "code_challenge" | "api_token"
            | "accesstoken" | "refreshtoken" | "clientsecret" | "idtoken" | "codeverifier"
            | "code" | "state" | "login_hint" | "error_description" | "assertion" | "client_assertion" =>
                tail.trim_start_matches([' ', '"', '\'', '\\']).starts_with([':', '='])
                    || (word.starts_with("--") && tail.starts_with(' ')),
            _ => false,
        };
        if sensitive {
            end = lower.len() - tail.len();
            break;
        }
    }
    if end == text.len() { text } else { format!("{} [redacted]", &text[..end]) }
}

// OS and library errors sometimes interpolate paths without quoting them.
// Their last component can contain spaces, so don't guess where a path ends.
fn path_start(line: &str) -> Option<usize> {
    line.char_indices().find_map(|(i, c)| {
        if i != 0 && !line[..i].ends_with(|ch: char| ch.is_whitespace() || "=:([{'\"".contains(ch)) {
            return None;
        }
        let tail = &line[i..];
        let bytes = tail.as_bytes();
        let drive = c.is_ascii_alphabetic() && bytes.get(1) == Some(&b':') && matches!(bytes.get(2), Some(b'\\' | b'/'));
        let root = c == '/' && bytes.get(1).is_some_and(|b| !b.is_ascii_whitespace());
        (drive || root || tail.starts_with("\\\\") || tail.starts_with("~/") ||
            tail.starts_with("./") || tail.starts_with("../") ||
            tail.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("file:/"))).then_some(i)
    })
}

/// Mask paths, addresses, preceding display names and quoted message and event titles.
pub fn redact(line: &str) -> String {
    let mut line = diagnostic(line);
    if let Some(start) = path_start(&line) {
        line.truncate(start);
        line.push_str("[path redacted]");
    }
    let c: Vec<char> = line.chars().collect();
    let local = |x: char| x.is_alphanumeric() || "._%+-'!#$&*=/^{}|`~?".contains(x);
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
            if start > 0 && !domain.is_empty() {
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
            Some(name) => diagnostic(&format!("{name}: {message}")),
            None => diagnostic(&message),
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

// Keep untrusted names out of the message template. The reference lets a
// support log correlate operations without exposing the underlying value.
fn format_record(r: &log::Record, private: bool, accounts: &Mutex<Vec<String>>) -> String {
    use std::fmt::Write;
    let fields = r.key_values();
    let account = fields.get(log::kv::Key::from_str("account")).and_then(|v| v.to_borrowed_str());
    let mut message = r.args().to_string();
    for key in ["folder", "path", "source_path", "destination_path", "detail", "imap_error"] {
        if let Some(value) = fields.get(log::kv::Key::from_str(key)) {
            if private && key == "imap_error" {
                let _ = write!(message, " Unreadable IMAP response [reference {}]", request_ref(&value.to_string()));
            } else if private {
                let _ = write!(message, " [{key} {}]", request_ref(&value.to_string()));
            } else {
                let _ = write!(message, " {key}={value}");
            }
        }
    }
    record_text(message, account, private, accounts)
}

fn open(path: &PathBuf) -> std::io::Result<std::fs::File> {
    private_log_file(crate::platform::permissions::private_file().create(true).append(true).open(path)?)
}

fn limit(target: &str, configured: log::LevelFilter) -> log::LevelFilter {
    use log::LevelFilter::*;
    // IMAP wire logs can contain credentials. HTML parser traces include
    // message text and tag attributes even when personal details are hidden.
    configured.min(match target.split("::").next().unwrap_or_default() {
        "async_imap" | "imap_proto" | "html5ever" | "markup5ever" => Warn,
        name if name.starts_with("thurn") => Trace,
        _ => Debug,
    })
}

impl log::Log for FileLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= limit(m.target(), level())
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        // html5ever emits the same warning for every misplaced table token.
        // Keep one diagnostic per process without dropping other parser warnings.
        static WARNED_TABLE: AtomicBool = AtomicBool::new(false);
        if r.level() == log::Level::Warn && r.target() == "html5ever::tree_builder"
            && r.args().as_str() == Some("foster parenting not implemented")
            && WARNED_TABLE.swap(true, Ordering::Relaxed)
        {
            return;
        }
        let text = format_record(r, REDACT.load(Ordering::Relaxed), &self.accounts);
        let line = format!("{} {:<5} {}: {}\n", jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S%.3f"), r.level(), diagnostic(r.target()), text);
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
        crate::platform::permissions::private_dir().recursive(true).create(dir)?;
        crate::platform::permissions::private_state_dir(dir)?;
    }
    if let Some(dir) = path.parent() && let Ok(key) = load_key(dir) {
        let _ = LOG_KEY.set(key);
    }
    let f = open(&path)?;
    let size = f.metadata()?.len();
    let prefs = crate::config::Bootstrap::read(&paths.config_file).unwrap_or_default();
    configure(&prefs.logging());
    if let Some(l) = crate::env("LOG").and_then(|v| v.into_string().ok()).as_deref().and_then(level_of) {
        LEVEL.store(l as usize, Ordering::Relaxed);
        FROM_ENV.store(true, Ordering::Relaxed);
    }
    let names = prefs.account_names();
    let logger = FileLog { out: Mutex::new((f, size)), accounts: Mutex::new(names), path: path.clone() };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(log::LevelFilter::Trace);
        // Record panics before chaining the default hook because the TUI hides stderr.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let bt = std::backtrace::Backtrace::force_capture().to_string();
            let bt = &bt[..bt.floor_char_boundary(bt.len().min(12 * 1024))];
            // A panic payload may contain a message body or configuration.
            let at = info.location().map(|l| l.to_string()).unwrap_or_default();
            log::error!(target: "thurn::panic", "panic at {at} {bt}");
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
    fn third_party_levels_are_capped() {
        use log::LevelFilter::*;
        for configured in [Off, Error, Warn, Info, Debug, Trace] {
            for (target, cap) in [("thurn::sync", Trace), ("reqwest::connect", Debug), ("rustls::client", Debug),
                ("async_imap::imap_stream", Warn), ("imap_proto::parser", Warn),
                ("html5ever::tokenizer", Warn), ("html5ever::tree_builder", Warn), ("markup5ever", Warn)] {
                for record in log::Level::iter() {
                    assert_eq!(record <= super::limit(target, configured), record <= configured && record <= cap);
                }
            }
        }
    }

    #[test]
    fn html_parser_keeps_message_content_out_of_logs() -> anyhow::Result<()> {
        // Install the process-wide logger only in an isolated test process.
        if std::env::var_os("THURN_HTML_LOG_CHILD").is_none() {
            for level in ["debug", "trace"] {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "logging::tests::html_parser_keeps_message_content_out_of_logs"])
                    .env("THURN_HTML_LOG_CHILD", "1").env("THURN_LOG", level).status()?;
                assert!(status.success(), "{level}");
            }
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let path = super::init(&crate::Paths { config_file: root.path().join("config.toml"), data_dir: root.path().join("data") })?;
        for redact in [true, false] {
            super::configure(&crate::config::LogPrefs { level: None, redact: Some(redact) });
            let page = thurn_render::html_to_text(r#"<p title="PrivateAttribute">PrivateBody</p>"#, 80);
            assert!(page.plain_text().contains("PrivateBody"));
            log::warn!(target: "html5ever::tree_builder", "foster parenting not implemented");
            log::warn!(target: "html5ever::tree_builder", "other parser warning");
            log::debug!("finished rendering test message");
        }
        log::logger().flush();
        let text = std::fs::read_to_string(path)?;
        assert_eq!(text.matches("finished rendering test message").count(), 2);
        assert_eq!(text.matches("foster parenting not implemented").count(), 1);
        assert_eq!(text.matches("other parser warning").count(), 2);
        assert!(!text.contains("PrivateBody") && !text.contains("PrivateAttribute"));
        Ok(())
    }

    #[test]
    fn xoauth2_sign_in_logs_no_credentials() -> anyhow::Result<()> {
        use std::{fs, io::{BufRead, Write}, process::Command};
        use base64::Engine;
        use crate::{Paths, config::Config, imap};
        // Process-global logger. Keep unrelated tests and their output out of the sample.
        if std::env::var_os("THURN_TRACE_CHILD").is_none() {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "logging::tests::xoauth2_sign_in_logs_no_credentials"])
                .env("THURN_TRACE_CHILD", "1").env("THURN_LOG", "trace").status()?;
            assert!(status.success());
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let paths = Paths { config_file: root.path().join("config.toml"), data_dir: root.path().join("data") };
        let access = "SyntheticToken-593281-must-not-appear";
        let password = "SyntheticPassword-806721";
        let refresh = "SyntheticRefresh-175924";
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("user=test@example.org\x01auth=Bearer {access}\x01\x01"));
        crate::platform::permissions::private_dir().recursive(true).create(paths.tokens())?;
        let token = serde_json::json!({"access_token":access,"refresh_token":refresh,"expires_at":4102444800i64});
        crate::platform::filesystem::replace_private(&paths.tokens().join("test.json"), crate::oauth::encode_token(token.to_string().as_bytes())?.as_ref())?;
        let path = super::init(&paths)?;
        super::REDACT.store(false, std::sync::atomic::Ordering::Relaxed);
        for (oauth, auth) in [(true, "method='oauth2',provider='google',client_id='test'".to_owned()),
            (false, format!("method='password',password='{password}'")),
            (false, format!("method='oauth2',provider='google',client_id='test',mail_password=true,password='{password}'"))] {
            crate::platform::filesystem::replace_private(&paths.config_file, format!("[[account]]\nname='test'\nidentity=[{{address='test@example.org'}}]\nimap={{host='imap.gmail.com',user='test@example.org'}}\nauth={{{auth}}}\n").as_bytes())?;
            let cfg = Config::load(&paths.config_file)?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let expected = encoded.clone();
            let server = std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut lines = std::io::BufReader::new(sock.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                if oauth {
                    assert!(request.contains("AUTHENTICATE XOAUTH2"));
                    write!(sock, "+ \r\n").unwrap();
                    assert!(lines.next().unwrap().unwrap() == expected);
                } else {
                    assert!(request.contains("LOGIN") && request.contains(password));
                }
                write!(sock, "{} OK authenticated\r\n", request.split_whitespace().next().unwrap()).unwrap();
                let caps = lines.next().unwrap().unwrap();
                write!(sock, "* CAPABILITY IMAP4rev1\r\n{} OK capabilities\r\n", caps.split_whitespace().next().unwrap()).unwrap();
            });
            crate::send::block_on(async {
                let stream: Box<dyn imap::Io> = Box::new(tokio::net::TcpStream::connect(addr).await?);
                imap::authenticate(&cfg.accounts[0], imap::credentials(&cfg.accounts[0], &paths).await?, async_imap::Client::new(stream)).await?;
                anyhow::Ok(())
            })?;
            server.join().unwrap();
        }
        log::logger().flush();
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("sign-in succeeded (XOAUTH2)") && text.contains("sign-in succeeded (password)"));
        for credential in [access, password, refresh, &encoded] {
            assert!(!credential.as_bytes().windows(9).any(|part| text.as_bytes().windows(9).any(|s| s == part)));
        }
        if let Some(dir) = std::env::var_os("THURN_EVIDENCE_DIR") {
            fs::create_dir_all(&dir)?;
            crate::platform::filesystem::replace_private(&std::path::Path::new(&dir).join("casa-6.5.1.log"), text.as_bytes())?;
        }
        Ok(())
    }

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
    fn paths_in_unstructured_errors_are_private() {
        for path in [
            "/Users/Alex Smith/Tax Planning/Mail",
            "/home/Alex Smith/Tax Planning",
            "file:///Volumes/Alex%20Smith/Tax%20Planning",
            "~/Alex Smith/Tax Planning",
            "../Alex Smith/Tax Planning",
            r"C:\Users\Alex Smith\Tax Planning",
            r"\\fileserver\Alex Smith\Tax Planning",
        ] {
            let err = format!("opening '{path}': permission denied");
            let text = redact(&err);
            assert!(text.starts_with("opening") && text.contains("[path redacted]"));
            assert!(!text.contains("Alex") && !text.contains("Planning"));
            assert_eq!(super::diagnostic(&err), err);
        }
        assert_eq!(redact("headers 23/75, IMAP/SMTP ready"), "headers 23/75, IMAP/SMTP ready");
    }

    #[test]
    fn hides_people() {
        assert_eq!(redact("rule Bills: “Invoice 42 from ACME”: move to Bills"), "rule Bills: “***”: move to Bills");
        assert_eq!(redact("sent to bob.smith+x@mail.example.com from Alice Smith <alice@example.org>"), "sent to *** from *** <***>");
        assert_eq!(redact("work: imap.example.com:993 connected"), "work: imap.example.com:993 connected");
        assert_eq!(redact("user@localhost"), "***");
    }

    #[test]
    fn credentials_never_depend_on_personal_detail_preferences() {
        let accounts = std::sync::Mutex::new(Vec::new());
        for private in [true, false] {
            for raw in [
                "Authorization: Bearer private-value",
                "Proxy-Authorization: Basic private-value",
                "Cookie: session=private-value",
                "Set-Cookie: session=private-value",
                "rejected bEaReR\tprivate-value",
                "échec: Basic private-value",
                "AUTHENTICATE XOAUTH2 private-value",
                r#"{"refresh_token": "private-value"}"#,
                r#"{"accessToken":"private-value"}"#,
                "client_secret = 'private-value with spaces'",
                "password_cmd = \"echo private-value\"",
                "Token { token: Some(\"private-value\") }",
                "command --password private-value",
                "/?code=private-value&state=s",
                "state=private-value&error=access_denied",
                "code_verifier=private-value",
                "TOML parse error at line 3\n3 | private-value",
                "https://server.example.org/stuff/private-value?sign=private-value",
                "https://user:private-value@graph.microsoft.com/path",
                "https://host.example.org/search?filter='private-value'",
            ] {
                let output = super::record_text(raw.into(), Some("account"), private, &accounts);
                assert!(!output.contains("private-value"), "{output}");
            }
        }
        assert_eq!(super::diagnostic("token request failed: invalid_grant: AADSTS65001"),
                   "token request failed: invalid_grant: AADSTS65001");
    }

    #[test]
    fn log_records_stay_on_one_line_and_exclude_raw_input() {
        use log::Log;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thurn.log");
        let logger = super::FileLog {
            out: std::sync::Mutex::new((super::open(&path).unwrap(), super::MAX)),
            path: path.clone(), accounts: Default::default(),
        };
        logger.log(&log::Record::builder().target("thurn\r\nspoof").level(log::Level::Error)
            .args(format_args!("failure\r\n\u{202e}bogus\u{2028}\x1b[31m Authorization: Bearer private-value")).build());
        logger.flush();
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(path.with_extension("log.1").exists());
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains("failure") && !log.contains("private-value"));
        assert!(!log.trim_end().contains(['\r','\n','\u{202e}','\u{2028}','\x1b']));
        let parser = crate::sync::brief(&anyhow::anyhow!("input: [65, 66, 67]"));
        assert!(parser.contains("reference") && !parser.contains("ABC") && !parser.contains("65, 66"));
        let large = super::diagnostic(&"x".repeat(20000));
        assert!(large.len() < 100 && large.contains("oversized"));
    }

    #[cfg(unix)]
    #[test]
    fn logs_and_keys_reject_links_before_changing_permissions() -> std::io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("thurn.log");
        let key = dir.path().join("log-key");
        let other = dir.path().join("other");
        std::fs::write(&other, [42; 32])?;
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644))?;
        std::fs::hard_link(&other, &path)?;
        std::fs::hard_link(&other, &key)?;
        assert!(super::open(&path).is_err());
        assert!(super::load_key(dir.path()).is_err());
        assert_eq!(std::fs::metadata(&other)?.permissions().mode() & 0o777, 0o644);
        for p in [&key, &path] {
            std::fs::remove_file(p)?;
            symlink(&other, p)?;
        }
        assert!(super::open(&path).is_err());
        assert!(super::load_key(dir.path()).is_err());
        for p in [&key, &path] {
            std::fs::remove_file(p)?;
            std::fs::write(p, [1;32])?;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644))?;
        }
        super::open(&path)?;
        super::load_key(dir.path())?;
        for p in [&key, &path] {
            assert_eq!(std::fs::metadata(p)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }
}
