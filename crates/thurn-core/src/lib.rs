pub mod accounts;

/// Build metadata: version, Git revision, nearest tag, branch, and build date.
/// Revision has +changes only when packaging pass THURN_GIT_HASH with it.
pub mod build {
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");
    pub const HASH: &str = env!("THURN_GIT_HASH");
    pub const TAG: &str = env!("THURN_GIT_TAG");
    pub const BRANCH: &str = env!("THURN_GIT_BRANCH");
    pub const DATE: &str = env!("THURN_BUILD_DATE");

    pub fn version(program: &str) -> String {
        format!("{program} {VERSION}\n  commit  {HASH}\n  tag     {TAG}\n  branch  {BRANCH}\n  built   {DATE}")
    }

    pub fn describe() -> String {
        format!("{VERSION} ({HASH}, tag {TAG}, branch {BRANCH}, built {DATE})")
    }
}
pub mod addressbook;
mod dav_sync;
pub mod dav_client;
pub mod ids;
pub use dav_sync::SyncOutcome;
pub mod actions;
pub mod attachments;
pub mod calendar;
pub mod calendar_activity;
pub mod compose;
pub mod checks;
pub mod config;
pub mod contacts;
pub mod filters;
pub mod folder_tree;
pub mod graph_calendar;
pub mod graph { pub mod client; }
pub mod graph_contacts;
pub mod graph_mail;
mod graph_inbox;
pub mod logging;
pub mod crypto;
pub mod imap;
pub mod invite;
pub mod jmap;
mod jmap_contacts;
mod jmap_calendar;
pub mod maildir;
pub mod oauth;
pub mod partial;
mod platform;
mod model;
pub mod rules;
pub mod search;
pub mod secrets;
pub mod sharing;
pub mod send;
pub mod store;
pub mod sync;
pub mod threads;

/// Follow HTTPS redirects for feeds and downloads. A local HTTP fixture
/// may redirect within its own origin, never to a different HTTP service.
fn secure_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let url = attempt.url();
        if attempt.previous().len() >= 10 {
            attempt.error("Too many redirects")
        } else if thurn_dav::require_https(url).is_ok()
            && (url.scheme() == "https" || attempt.previous().last().is_some_and(|p| p.origin() == url.origin()))
        {
            attempt.follow()
        } else {
            attempt.error("Refusing insecure redirect")
        }
    })
}

use std::path::PathBuf;

/// Call once at executable startup, before starting any workers. On glibc,
/// freeing a large MIME buffer can raise the adaptive mmap threshold for
/// subsequent downloads. Each worker can then retain megabytes of freed
/// buffers in its heap. Keep large allocations eligible for direct release.
pub fn configure_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        if std::env::var("GLIBC_TUNABLES").is_ok_and(|s| {
            s.split(':').any(|v| v.starts_with("glibc.malloc."))
        }) {
            return;
        }
        // SAFETY: mallopt takes two integers and is called before threading.
        // Failure leaves the allocator's existing policy in effect.
        if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_none() {
            unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 512 * 1024) };
        }
        // Reuse heaps across short-lived workers instead of retaining a
        // separate high-water mark for each concurrent download or query.
        if std::env::var_os("MALLOC_ARENA_MAX").is_none()
            && std::env::var_os("MALLOC_ARENA_TEST").is_none()
        {
            unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) };
        }
    }
}

/// Characters that reorder or hide the text around them in sender-supplied names, subjects and
/// file names (`invoice\u{202E}fdp.html` shows as `invoicelmth.pdf`).
fn invisible(ch: char) -> bool {
    matches!(ch, '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Remove bidirectional controls and zero-width characters. Keep a zero-width joiner or
/// non-joiner between two non-ASCII characters, where emoji sequences and several scripts need it.
pub fn visible_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(invisible) {
        return text.into();
    }
    let chars: Vec<char> = text.chars().collect();
    let joins = |i: usize| i > 0 && chars.get(i - 1).is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !invisible(*c))
        && chars.get(i + 1).is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !invisible(*c));
    chars.iter().enumerate().filter(|&(i, &c)| !invisible(c) || (matches!(c, '\u{200C}' | '\u{200D}') && joins(i)))
        .map(|(_, c)| c).collect::<String>().into()
}

/// Make text safe for a terminal. Multiline output keeps line breaks and tabs.
pub fn terminal_text(text: &str, multiline: bool) -> std::borrow::Cow<'_, str> {
    match visible_text(text) {
        std::borrow::Cow::Borrowed(text) => controls_replaced(text, multiline),
        std::borrow::Cow::Owned(text) => controls_replaced(&text, multiline).into_owned().into(),
    }
}

fn controls_replaced(text: &str, multiline: bool) -> std::borrow::Cow<'_, str> {
    let replace = |ch: char| ch.is_control() && !(multiline && matches!(ch, '\n' | '\t'));
    if !text.chars().any(replace) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if multiline && ch == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        out.push(if replace(ch) { ' ' } else { ch });
    }
    out.into()
}

/// Write executable test script from child process. Write fd live only in
/// child, so fork in other test thread cannot hold it and exec never gets
/// ETXTBSY.
#[cfg(all(test, unix))]
pub(crate) fn write_script(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(body.as_bytes())?;
    let status = child.wait()?;
    if status.success() { Ok(()) } else { Err(std::io::Error::other(format!("write {}: {status}", path.display()))) }
}

#[cfg(test)]
mod terminal_output_tests {
    use super::terminal_text;

    #[test]
    fn text_cannot_reorder_or_hide_itself() {
        use super::visible_text;
        assert_eq!(terminal_text("invoice\u{202E}fdp.html", false), "invoicefdp.html");
        assert_eq!(visible_text("pay\u{200D}pal \u{2066}x\u{2069}\u{200B}\u{FEFF}\u{200F}"), "paypal x");
        // Joiners that shape emoji and scripts stay.
        let family = "👨\u{200D}👩\u{200D}👧";
        assert_eq!(visible_text(family), family);
        assert_eq!(visible_text("می\u{200C}خواهم"), "می\u{200C}خواهم");
        assert_eq!(visible_text("a\u{200C}\u{202E}"), "a");
        assert!(matches!(visible_text("plain"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn fields_stay_on_one_line_and_bodies_keep_their_layout() {
        let input = "Résumé\tA\r\nB\rC\u{0007}D\u{0085}E\u{001b}";
        assert_eq!(terminal_text(input, false), "Résumé A  B C D E ");
        assert_eq!(terminal_text(input, true), "Résumé\tA\nB C D E ");
    }
}

/// Supply a default for dependencies that consult the process-wide rustls provider.
pub fn ensure_crypto() {
    use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};

    if CryptoProvider::get_default().is_none() {
        // A concurrent initializer may already have installed the provider.
        let _ = aws_lc_rs::default_provider().install_default();
    }
}

fn tls_provider() -> std::sync::Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    ensure_crypto();
    tokio_rustls::rustls::crypto::CryptoProvider::get_default()
        .expect("rustls provider installed by ensure_crypto")
        .clone()
}

/// IMAP and OAuth use the bundled WebPKI roots on all platforms.
fn webpki_tls_config() -> tokio_rustls::rustls::ClientConfig {
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .expect("rustls provider supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// `THURN_<name>` from the environment: HOME, LOG, KEYRING.
pub fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("THURN_{name}"))
}

/// A path with `~` for the home folder.
pub fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/").or_else(|| (p == "~").then_some("")) {
        Some(rest) => directories::BaseDirs::new().map(|b| b.home_dir().join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

/// Where thurn keeps its files. `THURN_HOME` overrides the platform default
/// (useful for tests and for keeping several setups apart).
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> anyhow::Result<Self> {
        if let Some(home) = env("HOME") {
            let home = PathBuf::from(home);
            #[cfg(windows)]
            let home = platform::permissions::prepare_profile(&std::path::absolute(home)?)?;
            return Ok(Self { config_file: home.join("config.toml"), data_dir: home.join("data") });
        }
        let dirs = directories::ProjectDirs::from("", "", "thurn")
            .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
        #[cfg(windows)]
        {
            let home = platform::permissions::prepare_profile(dirs.data_local_dir())?;
            Ok(Self { config_file: home.join("config.toml"), data_dir: home.join("data") })
        }
        #[cfg(unix)]
        Ok(Self { config_file: dirs.config_dir().join("config.toml"), data_dir: dirs.data_dir().to_path_buf() })
    }

    pub fn db(&self) -> PathBuf {
        self.data_dir.join("thurn.db")
    }
    /// Default Maildir root for external clients. Accounts with a custom mail_dir use their
    /// configured root.
    pub fn mail(&self) -> PathBuf {
        self.data_dir.join("mail")
    }

    /// Where each account's mail folder is: its `mail_dir`, else `mail()`.
    /// Read from the config file as it is now.
    pub fn mail_roots(&self) -> std::collections::HashMap<String, PathBuf> {
        self.read_mail_roots().unwrap_or_default()
    }

    pub(crate) fn read_mail_roots(&self) -> anyhow::Result<std::collections::HashMap<String, PathBuf>> {
        Ok(self.mail_locations()?.0.into_iter().map(|(name, mut path)| {
            path.pop();
            (name, path)
        }).collect())
    }

    /// Full paths to the managed account directories, and separate local archives.
    pub(crate) fn mail_locations(&self) -> anyhow::Result<(std::collections::HashMap<String, PathBuf>, Vec<config::LocalMailbox>)> {
        let (accounts, local) = config::Bootstrap::read(&self.config_file)?.locations()?;
        Ok((accounts
            .into_iter()
            .filter(|a| !a.mail_archived)
            .map(|a| {
                let root = a.mail_dir.filter(|d| !d.trim().is_empty()).map(|d| expand_home(d.trim())).unwrap_or_else(|| self.mail());
                platform::permissions::check_mail_root(&root)?;
                let leaf = match a.maildir_name {
                    Some(leaf) => { maildir::validate_name(&leaf)?; PathBuf::from(leaf) }
                    None => maildir::account_dir(&a.name),
                };
                Ok((a.name, root.join(leaf)))
            })
            .collect::<anyhow::Result<_>>()?, local))
    }
    /// Calendar invites land here as plain .ics files for a calendar app to pick up.
    pub fn invites(&self) -> PathBuf {
        self.data_dir.join("invites")
    }
    /// Whether these are the standard places (not `THURN_HOME` or a test's).
    fn standard(&self) -> bool {
        env("HOME").is_none()
            && directories::ProjectDirs::from("", "", "thurn").is_some_and(|d| if cfg!(windows) { d.data_local_dir().join("data") == self.data_dir } else { d.data_dir() == self.data_dir })
    }

    /// The log file (see `logging`): with the standard places in the XDG
    /// state folder (~/.local/state/thurn), else next to the data.
    pub fn log(&self) -> PathBuf {
        if self.standard()
            && let Some(dir) = directories::ProjectDirs::from("", "", "thurn").and_then(|d| d.state_dir().map(|p| p.to_path_buf()))
        {
            return dir.join("thurn.log");
        }
        self.data_dir.join("thurn.log")
    }

    /// Store editor drafts, exported attachments, and drag files under XDG_RUNTIME_DIR/thurn when
    /// available. Otherwise use the data directory.
    pub fn tmp(&self) -> PathBuf {
        if self.standard()
            && let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir())
        {
            return run.join("thurn");
        }
        self.data_dir.join("tmp")
    }
    pub(crate) fn credentials(&self) -> PathBuf {
        self.data_dir.join("credentials-v2")
    }
    pub fn tokens(&self) -> PathBuf {
        self.data_dir.join("tokens")
    }
}

/// Replace a private UI state file without a predictable staging pathname.
pub fn save_ui_state(path: &std::path::Path, state: &str) -> std::io::Result<()> {
    platform::filesystem::replace_private(path, state.as_bytes())
}

/// Format a Unix timestamp in the system time zone. Invalid message dates display as blank.
pub fn format_local(seconds: i64, format: &str) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime(format).to_string())
        .unwrap_or_default()
}

pub use platform::launch::configured_command;

/// An editor or browser file in the profile's private temporary directory.
/// TempPath owns cleanup even if the editor replaces the file by renaming.
pub struct PrivateText(tempfile::TempPath);

impl PrivateText {
    pub fn create(paths: &Paths, stem: &str, ext: &str, text: &str) -> std::io::Result<Self> {
        use platform::permissions;
        use std::io::Write;
        if !stem.bytes().chain(ext.bytes()).all(|b| b.is_ascii_alphanumeric()) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let dir = paths.tmp();
        permissions::private_temp_dir(&dir)?;
        let mut file = tempfile::Builder::new()
            .prefix(&format!("{stem}-")).suffix(&format!(".{ext}")).rand_bytes(16)
            .make_in(dir, |p| permissions::private_file().create_new(true).open(p))?;
        file.write_all(text.as_bytes())?;
        Ok(Self(file.into_temp_path()))
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn read(&self) -> std::io::Result<String> {
        std::io::read_to_string(platform::permissions::open_regular(self.path())?)
    }

    pub fn keep(mut self) -> PathBuf {
        self.0.disable_cleanup(true);
        self.path().to_owned()
    }
}

impl Drop for PrivateText {
    fn drop(&mut self) {
        let mut backup = self.path().as_os_str().to_owned();
        backup.push("~");
        let _ = std::fs::remove_file(backup);
    }
}

#[cfg(test)]
mod private_text_tests {
    use super::*;
    use std::{fs, io};

    fn profile(dir: &tempfile::TempDir) -> Paths {
        Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().to_owned() }
    }

    #[test]
    fn editor_replacement_and_cleanup_leave_other_files_alone() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(&home);
        let draft = PrivateText::create(&paths, "draft", "txt", "original")?;
        let kept = PrivateText::create(&paths, "draft", "txt", "retain")?.keep();
        let path = draft.path().to_owned();
        assert_ne!(path, kept);
        let sibling = paths.tmp().join("other");
        fs::create_dir(&sibling)?;
        let backup = path.with_extension("txt~");
        fs::rename(&path, &backup)?;
        fs::write(&path, "replacement")?;
        assert_eq!(draft.read()?, "replacement");
        drop(draft);
        assert!(!path.exists() && !backup.exists());
        assert!(sibling.is_dir());
        assert_eq!(fs::read_to_string(kept)?, "retain");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn private_text_rejects_links_and_secures_existing_directory() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir()?;
        let paths = profile(&home);
        let dir = paths.tmp();
        let other = home.path().join("other");
        fs::create_dir(&other)?;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755))?;
        symlink(&other, &dir)?;
        let create = || PrivateText::create(&paths, "edit", "vcf", "private");
        assert!(create().is_err());
        assert_eq!(other.metadata()?.permissions().mode() & 0o777, 0o755);
        fs::remove_file(&dir)?;
        fs::rename(other, &dir)?;
        let file = create()?;
        assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);
        assert_eq!(file.path().metadata()?.permissions().mode() & 0o777, 0o600);
        let collision = platform::permissions::private_file().create_new(true).open(file.path());
        assert_eq!(collision.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(file.read()?, "private");
        fs::remove_file(file.path())?;
        symlink(home.path().join("config.toml"), file.path())?;
        fs::write(&paths.config_file, "other")?;
        assert!(file.read().is_err());
        drop(file);
        assert_eq!(fs::read_to_string(paths.config_file)?, "other");
        Ok(())
    }
}

#[test]
fn ui_state_replaces_atomically() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ui");
    save_ui_state(&path, "original")?;
    #[cfg(unix)]
    let old = std::fs::File::open(&path)?;
    save_ui_state(&path, "second")?;
    assert_eq!(std::fs::read_to_string(&path)?, "second");
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        assert_ne!(old.metadata()?.ino(), path.metadata()?.ino());
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    }
    Ok(())
}
