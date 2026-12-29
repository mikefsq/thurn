//! Submit outgoing messages through SMTP, JMAP or Microsoft Graph and handle sent copies and reply flags.

pub mod outbox;
mod recovery;
pub(crate) mod submit;
pub use recovery::{EditorCopy, unconfirmed_id};

use crate::Paths;
use crate::compose::{Built, Draft, DraftSource};
use crate::config::{Account, Auth, Security};
use crate::store::{self, Store};
use crate::{imap, oauth};
use submit::{Submit, Transport};
use anyhow::{Context, Result};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::address::Envelope;
use std::path::PathBuf;
use std::time::Duration;

/// Greeting, TLS, EHLO and sign-in together. lettre itself limits only TCP connect.
const SETUP_LIMIT: Duration = Duration::from_secs(120);
/// Reply to QUIT changes nothing. Do not wait long.
const QUIT_LIMIT: Duration = Duration::from_secs(5);

/// RFC 5321 gives server 10 minutes to accept data. Add upload time at 16 KiB/s, so slow line with
/// big attachment never becomes an uncertain send.
fn send_limit(bytes: usize) -> Duration {
    Duration::from_secs(600 + bytes as u64 / (16 * 1024))
}

async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout(limit, work).await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the SMTP server stopped answering").into())
}

/// The account's SMTP sign-in: credentials and mechanisms (none for the
/// plain-text test servers).
async fn smtp_login(acct: &Account, paths: &Paths) -> Result<Option<(Credentials, Vec<Mechanism>)>> {
    acct.require_mail()?;
    crate::ensure_crypto();
    let smtp = acct.smtp.as_ref().with_context(|| format!("account {}: no [account.smtp] configured", acct.name))?;
    acct.check_oauth_mail()?;
    if smtp.security == Security::Plain {
        return Ok(None); // local test servers only: no encryption, no login
    }
    let user = smtp.user.clone().unwrap_or_else(|| acct.user().to_string());
    Ok(Some(match &acct.auth {
        Auth::Password { .. } | Auth::Token { .. } | Auth::Oauth2 { mail_password: true, .. } => {
            (Credentials::new(user, imap::password(acct).await?), vec![Mechanism::Plain, Mechanism::Login])
        }
        Auth::Oauth2 { .. } => (Credentials::new(user, oauth::access_token(acct, paths).await?), vec![Mechanism::Xoauth2]),
    }))
}

/// The account's SMTP connection settings, signed in (password or XOAUTH2).
pub async fn test_smtp(acct: &Account, paths: &Paths) -> Result<()> {
    let smtp = acct.smtp.as_ref().context("no [account.smtp] configured")?;
    let host = smtp.security.connect_host(&smtp.host, "SMTP")?;
    let login = smtp_login(acct, paths).await?;
    let mut conn = within(SETUP_LIMIT, smtp_connect(smtp, host, &login)).await??;
    let _ = within(QUIT_LIMIT, conn.quit()).await;
    Ok(())
}

/// Establish the SMTP session before submission so any failure here is safe to retry.
async fn smtp_connect(
    smtp: &crate::config::Smtp,
    host: &str,
    login: &Option<(Credentials, Vec<Mechanism>)>,
) -> Result<AsyncSmtpConnection, lettre::transport::smtp::Error> {
    let hello = ClientId::default();
    let tls = match smtp.security {
        Security::Plain => None,
        _ => Some(TlsParameters::new(smtp.host.clone())?),
    };
    let wrapped = if smtp.security == Security::Tls { tls.clone() } else { None };
    let mut conn = AsyncSmtpConnection::connect_tokio1(
        (host, smtp.port()),
        Some(Duration::from_secs(60)),
        &hello,
        wrapped,
        None,
    )
    .await?;
    if smtp.security == Security::Starttls
        && let Some(tls) = tls
    {
        conn.starttls(tls, &hello).await?;
    }
    if let Some((creds, mechanisms)) = login {
        conn.auth(mechanisms, creds).await?;
    }
    Ok(conn)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Smtp,
    Jmap,
    /// Microsoft Graph: Exchange filed the Sent copy itself.
    Graph,
}

pub use thurn_net::delivery::{NotSent, Refused, not_sent, refused};

/// After sign-in, an SMTP refusal or local validation failure confirms that delivery failed. A
/// timeout, disconnect, or malformed reply can occur after acceptance, making a retry unsafe.
/// Connection and sign-in failures precede submission.
fn smtp_refused(e: &lettre::transport::smtp::Error) -> bool {
    e.is_transient() || e.is_permanent() || e.is_client()
}

/// Submit through the configured transport. A [`NotSent`] error confirms that a retry cannot
/// duplicate delivery.
pub async fn transmit(acct: &Account, paths: &Paths, built: &Built) -> Result<Route> {
    acct.require_mail()?;
    if acct.is_jmap() && acct.smtp.is_none() {
        return crate::jmap::submit(acct, paths, built).await.map(|()| Route::Jmap);
    }
    // Use SMTP when a message exceeds Graph's submission size limit.
    if acct.sends_through_graph() && !(acct.smtp.is_some() && crate::graph_mail::too_big(built)) {
        return crate::graph_mail::send(acct, paths, built).await.map(|()| Route::Graph);
    }
    let setup = async {
        let smtp = acct.smtp.as_ref().with_context(|| format!("account {}: no [account.smtp] configured", acct.name))?;
        let envelope = Envelope::new(
            Some(built.envelope_from.parse().context("bad From address")?),
            built.recipients.iter().map(|r| r.parse().with_context(|| format!("bad address {r}"))).collect::<Result<_>>()?,
        )?;
        let host = smtp.security.connect_host(&smtp.host, "SMTP")?;
        Ok::<_, anyhow::Error>((smtp, host, envelope, smtp_login(acct, paths).await?))
    };
    let (smtp, host, envelope, login) = setup.await.map_err(|e| e.context(NotSent))?;
    let via = || format!("sending via {}:{}", smtp.host, smtp.port());
    let connected = within(SETUP_LIMIT, smtp_connect(smtp, host, &login)).await
        .map_err(|e| e.context(NotSent).context(via()))?;
    let sent = match connected {
        Err(e) => Err((e, true)),
        Ok(mut conn) => {
            // No NotSent on timeout: server may have accepted the message.
            let sent = within(send_limit(built.message.len()), conn.send(&envelope, &built.message)).await
                .with_context(via)?;
            let _ = within(QUIT_LIMIT, conn.abort()).await;
            sent.map_err(|e| (e, false))
        }
    };
    match sent {
        Ok(_) => Ok(Route::Smtp),
        // Microsoft tenants can disable SMTP authentication. A refusal before submission permits
        // Graph fallback.
        Err((e, _)) if acct.is_microsoft() && sign_in_refused(&e) && !crate::graph_mail::too_big(built) => {
            log::warn!(account = acct.name.as_str(); "Microsoft refused SMTP sign-in ({e}); sending through Microsoft Graph");
            crate::graph_mail::send(acct, paths, built)
                .await
                .map(|()| Route::Graph)
                .map_err(|g| g.context(format!("Microsoft refused SMTP sign-in ({e}), and Graph couldn't send it either")))
        }
        Err((e, connecting)) => {
            let refused = connecting || smtp_refused(&e);
            let permanent = !connecting && e.is_permanent();
            let e = anyhow::Error::new(e);
            let e = if permanent { e.context(Refused) } else { e };
            let e = if refused { e.context(NotSent) } else { e };
            Err(e.context(via()))
        }
    }
}

/// Identify SMTP authentication refusals before message submission, including tenants that disable
/// SMTP AUTH.
fn sign_in_refused(e: &lettre::transport::smtp::Error) -> bool {
    let code = e.status().map(|c| c.to_string()).unwrap_or_default();
    ["535", "534", "530"].contains(&code.as_str()) || e.to_string().contains("5.7.139")
}

/// Use the actual transport to decide whether a Sent copy is needed. Exchange files Graph
/// submissions even after SMTP fallback.
pub(crate) fn files_copy(acct: &Account, route: Route) -> bool {
    route != Route::Graph && client_files_sent_smtp(acct)
}

fn client_files_sent_smtp(acct: &Account) -> bool {
    match &acct.smtp {
        Some(s) => s.client_saves_sent(),
        None => acct.is_jmap(),  // JMAP requires a separate operation to file the Sent copy.
    }
}

/// Sends a message built elsewhere and files its Sent copy (when the
/// server doesn't); the copy reaches the server with the next sync.
pub async fn transmit_and_file(acct: &Account, paths: &Paths, built: &Built) -> Result<()> {
    transmit_and_file_with(acct, paths, built, &Transport).await
}

async fn transmit_and_file_with(acct: &Account, paths: &Paths, built: &Built, server: &impl Submit) -> Result<()> {
    let route = server.submit(acct, paths, built).await?;
    if files_copy(acct, route) {
        let store = Store::open(paths)?;
        if store.deliver_local(&acct.name, "sent", &built.sent_copy, store::SEEN)?.is_none() {
            log::warn!(account = acct.name.as_str(); "no Sent folder for the copy of {}", built.message_id);
        }
    }
    Ok(())
}

/// Build and transmit the draft, file the Sent copy and mark the source answered. The caller
/// handles recovery on failure.
async fn send_draft(acct: &Account, paths: &Paths, store: &mut Store, draft: &Draft, server: &impl Submit) -> Result<String> {
    acct.require_mail()?;
    anyhow::ensure!(acct.name == draft.account, "draft belongs to account {}", draft.account);
    let built = crate::sharing::build(paths, draft).await?;
    let previous = unconfirmed_id(paths, draft)?;
    recovery::record(paths, draft, Some(&built.message_id)).context("Cannot record delivery attempt")?;
    let route = match server.submit(acct, paths, &built).await {
        Ok(route) => route,
        Err(e) if e.downcast_ref::<NotSent>().is_some() || not_sent(&e) => {
            // A rejected retry cannot settle an earlier ambiguous attempt.
            recovery::record(paths, draft, previous.as_deref())?;
            return Err(e.context(NotSent));
        }
        Err(e) => return Err(e.context("Delivery unconfirmed. Check Sent or the outgoing server before sending it again")),
    };
    // Never turn a successful submission into a retryable failure.
    if let Err(e) = recovery::record(paths, draft, None) {
        log::warn!("Could not clear the delivery receipt: {e}");
    }
    let mut notes: Vec<String> = Vec::new();
    if let Some(origin) = &draft.origin
        && let Err(e) = store.record_sent_action(origin, &acct.name, &built.message_id) {
        notes.push(format!("could not index the sent message: {e:#}"));
    }
    if let Some(n) = &built.security_note {
        notes.push(n.clone());
    }
    if route == Route::Graph {
        notes.push("through Microsoft Graph; Exchange keeps the copy in Sent Items".into());
    }
    if files_copy(acct, route) {
        match store.deliver_local(&acct.name, "sent", &built.sent_copy, store::SEEN) {
            Ok(Some(_)) => notes.push("copy in Sent".into()),
            Ok(None) => notes.push("no Sent folder found for the copy".into()),
            Err(e) => notes.push(format!("could not file Sent copy: {e:#}")),
        }
    }
    if let Some(id) = draft.answers && let Err(e) = store.set_flag(id, store::ANSWERED, true) {
        notes.push(format!("could not mark original answered: {e:#}"));
    }
    let n = built.recipients.len();
    let mut summary = format!("sent to {n} recipient{} from {}", if n == 1 { "" } else { "s" }, draft.from.email);
    if !notes.is_empty() {
        summary.push_str(&format!(" ({})", notes.join(", ")));
    }
    Ok(summary)
}

/// Missing file paths survive draft saves and must be resolved before sending.
fn missing_attachments(draft: &Draft) -> Vec<std::path::PathBuf> {
    draft.attachments.iter().filter(|p| !p.is_file()).chain(&draft.unresolved).cloned().collect()
}

/// Preserve missing attachment references when saving to Drafts so they can be resolved after
/// reopening.
pub fn postpone(store: &Store, draft: &Draft) -> Result<Option<std::path::PathBuf>> {
    if let Some(p) = missing_attachments(draft).first() {
        anyhow::ensure!(draft.send_at.is_none(), "attachment not found: {}", p.display());
    }
    let built = draft.build_unchecked()?;
    crate::sharing::preserve(draft, &built.sent_copy)?;
    let result = if draft.send_at.is_some() {
        outbox::save_scheduled(store, draft, &built)
    } else {
        store.deliver_local(&draft.account, "drafts", &built.sent_copy, store::DRAFT | store::SEEN)
    };
    if !draft.shared.is_empty() && !matches!(result, Ok(Some(_))) {
        crate::sharing::discard_staging(draft, &built.sent_copy);
    }
    result
}

#[derive(Debug, Clone, Copy)]
pub enum ComposeAction { Send, Save, Schedule }

/// Acknowledge submission or persistence before the editor releases its draft.
pub async fn finish(acct: &Account, paths: &Paths, store: &mut Store, draft: Draft, action: ComposeAction) -> Result<String> {
    finish_with(acct, paths, store, draft, action, &Transport).await
}

async fn finish_with(acct: &Account, paths: &Paths, store: &mut Store, mut draft: Draft, action: ComposeAction, server: &impl Submit) -> Result<String> {
    acct.require_mail()?;
    anyhow::ensure!(acct.name == draft.account, "Draft account has changed");
    let key = recovery_key(&draft);
    let mut message = match action {
        ComposeAction::Send => match send_draft(acct, paths, store, &draft, server).await {
            Ok(summary) => summary,
            Err(e) if draft.check().is_err() => return Err(e),
            Err(e) => {
                // Preserve a failed send if the editor closed while waiting. A retry replaces that
                // composition's recovery draft.
                let mut recovery = draft.clone();
                recovery.send_at = None;
                recovery.replaces = None;
                let kept = match postpone(store, &recovery) {
                    Ok(Some(path)) => {
                        if let Ok(raw) = std::fs::read(&path) {
                            let source = outbox::saved_source(&recovery.account, &raw);
                            let earlier = RECOVERY.lock().unwrap().insert(key.clone(), (source, path));
                            if let Some(earlier) = earlier {
                                discard_recovery(acct, paths, store, earlier).await;
                            }
                        }
                        "Text kept in Drafts".to_string()
                    }
                    Ok(None) => keep_locally(paths, &recovery, anyhow::anyhow!("No Drafts folder")),
                    Err(save) => keep_locally(paths, &recovery, save),
                };
                return Err(e.context(kept));
            }
        },
        ComposeAction::Save | ComposeAction::Schedule => {
            let message = if matches!(action, ComposeAction::Schedule) {
                let at = draft.send_at.context("Choose a send time")?;
                draft.check()?;
                format!("Scheduled for {} (in Drafts until then).", crate::compose::fmt_send_at(at))
            } else {
                draft.send_at = None;
                let missing = missing_attachments(&draft);
                if missing.is_empty() {
                    "Saved to Drafts.".into()
                } else {
                    let names: Vec<String> = missing.iter().map(|p| p.display().to_string()).collect();
                    format!("Saved to Drafts. These attachments are missing: {}. Attach them again or remove them before sending.", names.join(", "))
                }
            };
            // Save the text locally because the editor may have closed before receiving the error.
            match postpone(store, &draft) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(anyhow::anyhow!("No Drafts folder found").context(keep_locally(paths, &draft, anyhow::anyhow!("No Drafts folder")))),
                Err(e) => {
                    let kept = keep_locally(paths, &draft, anyhow::anyhow!("{e:#}"));
                    return Err(e.context(kept));
                }
            }
            message
        }
    };
    if let Some(source) = &draft.replaces {
        let cleanup = async {
            if source.account == acct.name {
                outbox::remove_draft(store, acct, paths, source).await
            } else {
                let cfg = crate::config::Config::load(&paths.config_file)?;
                outbox::remove_draft(store, cfg.account(&source.account)?, paths, source).await
            }
        }.await;
        if let Err(e) = cleanup { message.push_str(&format!(" Previous draft cleanup failed: {e:#}")); }
    }
    let earlier = RECOVERY.lock().unwrap().remove(&key);
    if let Some(earlier) = earlier {
        discard_recovery(acct, paths, store, earlier).await;
    }
    Ok(message)
}

/// If Drafts is unavailable, preserve editor text in a private unsaved/COMPOSE-ID.txt file. Later
/// recovery attempts update the same file.
fn keep_locally(paths: &Paths, draft: &Draft, why: anyhow::Error) -> String {
    use crate::platform::{filesystem, permissions};
    let dir = paths.data_dir.join("unsaved");
    let name: String = draft.compose_id.chars().filter(char::is_ascii_alphanumeric).collect();
    let path = dir.join(format!("{}.txt", if name.is_empty() { "draft" } else { &name }));
    let written = permissions::private_dir().recursive(true).create(&dir)
        .and_then(|()| filesystem::replace_private(&path, draft.to_text().as_bytes()));
    match written {
        Ok(()) => format!("Could not save to Drafts ({why:#}). Text kept in {}", path.display()),
        Err(e) => format!("Could not save to Drafts ({why:#}), nor in {} ({e})", path.display()),
    }
}

type RecoveryCopies = std::collections::BTreeMap<String, (DraftSource, PathBuf)>;
static RECOVERY: std::sync::Mutex<RecoveryCopies> = std::sync::Mutex::new(RecoveryCopies::new());

/// The same composition ([`Draft::compose_id`]) in the same account. Edits
/// keep the key; another editor with identical headers has its own.
fn recovery_key(d: &Draft) -> String {
    format!("{:?}", (&d.account, &d.compose_id))
}

/// Remove a superseded recovery copy: from the server and index once synced,
/// or the local file if the sync hasn't picked it up yet.
async fn discard_recovery(acct: &Account, paths: &Paths, store: &mut Store, (source, path): (DraftSource, PathBuf)) {
    let result = async {
        if !outbox::remove_draft(store, acct, paths, &source).await? && path.is_file() {
            std::fs::remove_file(&path)?;
            crate::sharing::forget(paths, &source);
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        log::warn!(account = acct.name.as_str(); "could not remove the earlier copy of a failed send from Drafts: {e:#}");
    }
}

/// Save in the account's Templates folder for sync. Return None if the folder is missing.
pub fn save_template(store: &Store, draft: &Draft) -> Result<Option<std::path::PathBuf>> {
    let mut d = draft.clone();
    d.attachments.retain(|p| p.is_file());
    d.send_at = None;
    d.replaces = None;
    anyhow::ensure!(d.shared.is_empty(), "Remove shared files before saving a template.");
    let built = d.build_unchecked()?;
    store.deliver_local(&d.account, "templates", &built.sent_copy, store::SEEN)
}

/// Run sending from synchronous code (the CLI).
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime").block_on(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::submit::fake::Fake;

    /// Exercise TLS setup with the crypto providers linked into the production binary.
    #[tokio::test]
    async fn tls_modes_require_login() {
        let cfg: crate::config::Config = toml::from_str(
            r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "a@example.com"
            [account.imap]
            host = "imap.example.com"
            user = "a"
            [account.smtp]
            host = "smtp.example.com"
            [account.auth]
            method = "password"
            password = "p"
            "#,
        )
        .unwrap();
        let paths = Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() };
        let mut acct = cfg.accounts[0].clone();
        assert!(smtp_login(&acct, &paths).await.unwrap().is_some());
        acct.smtp.as_mut().unwrap().security = Security::Starttls;
        assert!(smtp_login(&acct, &paths).await.unwrap().is_some());
        let mut google = acct.clone();
        google.imap.as_mut().unwrap().host = "imap.gmail.com".into();
        google.smtp.as_mut().unwrap().host = "smtp.gmail.com".into();
        google.auth = toml::from_str("method='oauth2'\nprovider='google'\nmail_password=true\npassword='app'").unwrap();
        assert_eq!(smtp_login(&google, &paths).await.unwrap().unwrap(),
            (Credentials::new("a".into(), "app".into()), vec![Mechanism::Plain, Mechanism::Login]));
    }

    #[derive(Clone, Copy)]
    enum Script {
        DropAfterLogin,
        /// Hang up after the client's EHLO.
        DropAfterEhlo,
        /// Refuse the recipient.
        RefuseRcpt,
        /// Take the whole message, then hang up without answering.
        DropAfterData,
        /// Take the whole message, then refuse it.
        RefuseData,
        /// Take the whole message.
        Accept,
    }

    /// Loopback SMTP fixture with plaintext transport.
    fn local_draft(port: u16) -> (crate::config::Config, Draft) {
        let cfg: crate::config::Config = toml::from_str(&format!(
            r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "me@example.org"
            [account.imap]
            host = "127.0.0.1"
            user = "a"
            [account.smtp]
            host = "127.0.0.1"
            port = {port}
            security = "plain"
            [account.auth]
            method = "password"
            password = "p"
            "#
        ))
        .unwrap();
        let mut d = Draft::new(&cfg, "a").unwrap();
        d.to = crate::compose::parse_addrs("you@example.org");
        d.body = "hello".into();
        (cfg, d)
    }

    fn local(port: u16) -> (Account, Built) {
        let (cfg, d) = local_draft(port);
        (cfg.accounts[0].clone(), d.build().unwrap())
    }

    #[tokio::test]
    async fn immediate_delivery_review_survives_reopening_and_a_refused_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let (cfg, draft) = local_draft(fake_smtp(Script::DropAfterData).await);
        let raw = draft.build_unchecked()?.sent_copy;
        let mut store = Store::open(&paths)?;
        send_draft(&cfg.accounts[0], &paths, &mut store, &draft, &Transport).await.unwrap_err();
        let id = unconfirmed_id(&paths, &draft)?.unwrap();
        drop(store);
        let reopened = Draft::edit_as_new(&cfg, "a", &raw, true)?;
        assert_eq!(unconfirmed_id(&paths, &reopened)?.as_ref(), Some(&id));
        let mut store = Store::open(&paths)?;
        let (reject, _) = local(fake_smtp(Script::RefuseData).await);
        assert!(send_draft(&reject, &paths, &mut store, &reopened, &Transport).await.is_err());
        assert_eq!(unconfirmed_id(&paths, &reopened)?, Some(id));
        assert!(unconfirmed_id(&paths, &Draft::new(&cfg, "a")?)?.is_none());
        let (ok, _) = local(fake_smtp(Script::Accept).await);
        send_draft(&ok, &paths, &mut store, &reopened, &Transport).await?;
        assert!(unconfirmed_id(&paths, &reopened)?.is_none());
        Ok(())
    }

    /// Store with Drafts, Sent and an INBOX message that draft answers.
    fn answering() -> Result<(tempfile::TempDir, Paths, Account, Store, Draft, [PathBuf; 2])> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let (cfg, mut draft) = local_draft(1);
        let store = Store::open(&paths)?;
        let drafts = store.upsert_folder("a", "Drafts", Some("/"), Some("drafts"), true)?;
        let sent = store.upsert_folder("a", "Sent", Some("/"), Some("sent"), true)?;
        let inbox = store.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true)?;
        let raw = b"Message-ID: <orig@example.org>\r\n\r\nhi";
        store.insert_headers(inbox, &[store::parse_header(1, raw, None, raw.len() as u32, 0)])?;
        draft.answers = Some(store.uids_in(inbox)?[0].0);
        let folders = [store.dir(drafts)?, store.dir(sent)?];
        Ok((dir, paths, cfg.accounts[0].clone(), store, draft, folders))
    }

    fn files(dir: &std::path::Path) -> Vec<Vec<u8>> {
        crate::maildir::list(dir).unwrap().iter().map(|e| std::fs::read(dir.join(e.rel())).unwrap()).collect()
    }

    fn answered(store: &Store, draft: &Draft) -> bool {
        store.row(draft.answers.unwrap()).unwrap().unwrap().flags & store::ANSWERED != 0
    }

    #[tokio::test]
    async fn failed_send_keeps_text_and_only_ambiguous_one_keeps_receipt() -> Result<()> {
        for ambiguous in [true, false] {
            let (_dir, paths, acct, mut store, draft, [drafts, sent]) = answering()?;
            let server = Fake::new(|built| {
                // Crash during submission must leave receipt behind.
                assert_eq!(unconfirmed_id(&paths, &draft).unwrap().as_ref(), Some(&built.message_id));
                let e = anyhow::anyhow!("connection lost");
                Err(if ambiguous { e } else { e.context(NotSent) })
            });
            let err = finish_with(&acct, &paths, &mut store, draft.clone(), ComposeAction::Send, &server).await.unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("Text kept in Drafts"), "{text}");
            assert_eq!(text.contains("Delivery unconfirmed"), ambiguous, "{text}");
            assert_eq!(not_sent(&err), !ambiguous);
            assert_eq!(unconfirmed_id(&paths, &draft)?, ambiguous.then(|| server.sent()[0].clone()));
            let kept = files(&drafts);
            assert!(kept.len() == 1 && String::from_utf8_lossy(&kept[0]).contains("hello"));
            assert!(files(&sent).is_empty() && !answered(&store, &draft));
            assert_eq!(server.calls(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn accepted_send_marks_answered_and_files_copy_unless_graph_did() -> Result<()> {
        for (route, copies) in [(Route::Smtp, 1), (Route::Graph, 0)] {
            let (_dir, paths, acct, mut store, draft, [drafts, sent]) = answering()?;
            let server = Fake::new(|_| Ok(route));
            let said = finish_with(&acct, &paths, &mut store, draft.clone(), ComposeAction::Send, &server).await?;
            assert_eq!(said.contains("(copy in Sent)"), copies == 1, "{said}");
            assert_eq!(said.contains("Exchange keeps the copy"), copies == 0, "{said}");
            assert_eq!(files(&sent).len(), copies);
            assert!(files(&drafts).is_empty() && answered(&store, &draft));
            assert!(unconfirmed_id(&paths, &draft)?.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn transmit_and_file_copies_only_accepted_mail_graph_did_not_file() -> Result<()> {
        for (route, copies) in [(Some(Route::Smtp), 1), (Some(Route::Graph), 0), (None, 0)] {
            let (_dir, paths, acct, _store, draft, [_, sent]) = answering()?;
            let built = draft.build()?;
            let server = Fake::new(|_| route.context("refused"));
            assert_eq!(transmit_and_file_with(&acct, &paths, &built, &server).await.is_ok(), route.is_some());
            assert_eq!(files(&sent), vec![built.sent_copy.clone(); copies]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn self_signed_certificates_are_rejected() {
        use tokio_rustls::{TlsAcceptor, rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer}};
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = ServerConfig::builder_with_provider(thurn_auth::tls::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()], PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(tls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (socket, _) = listener.accept().await.unwrap();
                assert!(acceptor.accept(socket).await.is_err());
            }
        });
        let (mut acct, built) = local(addr.port());
        acct.imap.as_mut().unwrap().port = Some(addr.port());
        acct.smtp.as_mut().unwrap().security = Security::Tls;
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let imap = imap::connect(&acct, &paths()).await.err().unwrap();
            let smtp = transmit(&acct, &paths(), &built).await.unwrap_err();
            let oauth = tokio::task::spawn_blocking(move || crate::oauth::test_tls(&format!("https://{addr}/")))
                .await.unwrap().unwrap_err();
            for e in [imap, smtp, oauth] {
                assert!(format!("{e:#}").to_lowercase().contains("certificate"), "{e:#}");
            }
            server.await.unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn refused_starttls_fails_closed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for advertise in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                for smtp in [false, true] {
                    let (sock, _) = listener.accept().await.unwrap();
                    let (r, mut w) = sock.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let cap = if advertise { " STARTTLS" } else { "" };
                    if smtp {
                        w.write_all(b"220 test ESMTP\r\n").await.unwrap();
                        assert!(lines.next_line().await.unwrap().unwrap().starts_with("EHLO "));
                        let cap = if advertise { "250-STARTTLS\r\n" } else { "" };
                        w.write_all(format!("250-test\r\n{cap}250 AUTH PLAIN LOGIN\r\n").as_bytes()).await.unwrap();
                    } else {
                        w.write_all(format!("* OK [CAPABILITY IMAP4rev1{cap}] ready\r\n").as_bytes()).await.unwrap();
                    }
                    while let Some(line) = lines.next_line().await.unwrap() {
                        if smtp {
                            if line == "QUIT" { break; }
                            assert_eq!(line, "STARTTLS");
                            w.write_all(b"454 TLS unavailable\r\n").await.unwrap();
                        } else {
                            let (tag, verb) = line.split_once(' ').unwrap();
                            assert_eq!(verb, "STARTTLS");
                            w.write_all(format!("{tag} NO TLS unavailable\r\n").as_bytes()).await.unwrap();
                        }
                    }
                }
            });
            let (mut acct, built) = local(port);
            let imap = acct.imap.as_mut().unwrap();
            imap.port = Some(port);
            imap.security = Security::Starttls;
            acct.smtp.as_mut().unwrap().security = Security::Starttls;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                assert!(imap::connect(&acct, &paths()).await.is_err());
                assert!(not_sent(&transmit(&acct, &paths(), &built).await.unwrap_err()));
                server.await.unwrap();
            }).await.unwrap();
        }
    }

    /// Serve one SMTP session following `script`; returns the port.
    async fn fake_smtp(script: Script) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (r, mut w) = sock.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"220 fake\r\n").await.unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).await.unwrap() == 0 {
                    return;
                }
                let verb = line.get(..4).unwrap_or("").to_ascii_uppercase();
                let reply: &[u8] = match (verb.as_str(), script) {
                    ("EHLO", Script::DropAfterEhlo) => return,
                    ("EHLO", _) => b"250-fake\r\n250 8BITMIME\r\n",
                    ("RCPT", Script::RefuseRcpt) => b"550 no such user\r\n",
                    ("DATA", _) => {
                        w.write_all(b"354 go on\r\n").await.unwrap();
                        loop {
                            line.clear();
                            if r.read_line(&mut line).await.unwrap() == 0 || line == ".\r\n" {
                                break;
                            }
                        }
                        match script {
                            Script::DropAfterData => return,
                            Script::RefuseData => b"554 rejected\r\n",
                            _ => b"250 queued\r\n",
                        }
                    }
                    ("QUIT", Script::DropAfterLogin) => return,
                    ("QUIT", _) => b"221 bye\r\n",
                    _ => b"250 ok\r\n",
                };
                w.write_all(reply).await.unwrap();
            }
        });
        port
    }

    fn paths() -> Paths {
        Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() }
    }

    #[tokio::test]
    async fn remote_plain_mail_is_rejected_before_connecting() {
        let (mut acct, built) = local(25);
        acct.smtp.as_mut().unwrap().host = "mail.example.org".into();
        let imap = acct.imap.as_mut().unwrap();
        imap.host = "mail.example.org".into();
        imap.security = Security::Plain;
        let err = imap::connect(&acct, &paths()).await.err().unwrap();
        assert!(err.to_string().contains("TLS or STARTTLS for remote IMAP"));
        let err = test_smtp(&acct, &paths()).await.err().unwrap();
        assert!(err.to_string().contains("TLS or STARTTLS for remote SMTP"));
        let err = transmit(&acct, &paths(), &built).await.unwrap_err();
        assert!(not_sent(&err) && format!("{err:#}").contains("TLS or STARTTLS for remote SMTP"));
    }

    /// Nothing listening, or the session ended before MAIL FROM: certainly
    /// not sent. Only a hang-up after the message data is uncertain.
    #[tokio::test]
    async fn smtp_check_uses_the_sending_path() {
        for (script, ok) in [(Script::Accept, true), (Script::DropAfterLogin, true), (Script::DropAfterEhlo, false)] {
            let (acct, _) = local(fake_smtp(script).await);
            assert_eq!(test_smtp(&acct, &paths()).await.is_ok(), ok);
        }
    }

    #[tokio::test]
    async fn smtp_failures_before_the_data_are_not_sent() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (acct, built) = local(closed);
        let e = transmit(&acct, &paths(), &built).await.unwrap_err();
        assert!(not_sent(&e) && !refused(&e), "connection refused is retried: {e:#}");
        for (script, permanent) in [(Script::DropAfterEhlo, false), (Script::RefuseRcpt, true), (Script::RefuseData, true)] {
            let (acct, built) = local(fake_smtp(script).await);
            let e = transmit(&acct, &paths(), &built).await.unwrap_err();
            assert!(not_sent(&e), "{e:#}");
            assert_eq!(refused(&e), permanent, "5xx is a permanent refusal, a dropped greeting is not: {e:#}");
        }
        let (acct, built) = local(fake_smtp(Script::DropAfterData).await);
        let e = transmit(&acct, &paths(), &built).await.unwrap_err();
        assert!(!not_sent(&e), "lost acknowledgement must stay uncertain: {e:#}");
        let (acct, built) = local(fake_smtp(Script::Accept).await);
        assert_eq!(transmit(&acct, &paths(), &built).await.unwrap(), Route::Smtp);
    }

    /// Server goes silent at one point: after connect, after message data, or after QUIT.
    #[tokio::test]
    async fn silent_smtp_server_times_out() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (silent_at, unsent) in [("connect", Some(true)), (".", Some(false)), ("QUIT", None)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (acct, built) = local(listener.local_addr().unwrap().port());
            let server = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                let (mut last, mut data) = ("connect".to_string(), false);
                loop {
                    if last == silent_at {
                        // Skip the wait. Pause only now: paused time runs ahead of socket I/O.
                        tokio::time::pause();
                        std::future::pending::<()>().await;
                    }
                    let reply = match last.as_str() {
                        "connect" => "220 fake\r\n",
                        "DATA" => { data = true; "354 go\r\n" }
                        "." => { data = false; "250 queued\r\n" }
                        _ if data => "",
                        _ => "250 ok\r\n",
                    };
                    w.write_all(reply.as_bytes()).await.unwrap();
                    last = lines.next_line().await.unwrap().unwrap();
                }
            });
            let result = transmit(&acct, &paths(), &built).await;
            server.abort();
            tokio::time::resume();
            match unsent {
                Some(unsent) => {
                    let e = result.unwrap_err();
                    assert!(format!("{e:#}").contains("stopped answering"), "{e:#}");
                    assert_eq!(not_sent(&e), unsent, "{silent_at}: {e:#}");
                }
                None => assert_eq!(result.unwrap(), Route::Smtp),
            }
        }
    }

    #[test]
    fn graph_statuses_that_can_clear_up_are_not_permanent() {
        let e = |s: u16| anyhow::anyhow!("graph").context(reqwest::StatusCode::from_u16(s).unwrap());
        assert!(refused(&e(400)) && refused(&e(413)));
        for s in [401, 403, 408, 429, 500, 503] {
            assert!(!refused(&e(s)), "{s}");
        }
    }

    /// An unresolvable host is a connection failure, not an uncertain send.
    #[tokio::test]
    async fn smtp_unknown_host_is_not_sent() {
        let (mut acct, built) = local(25);
        acct.smtp.as_mut().unwrap().host = "unused.invalid".into();
        acct.smtp.as_mut().unwrap().security = Security::Tls;
        let e = transmit(&acct, &paths(), &built).await.unwrap_err();
        assert!(not_sent(&e), "{e:#}");
    }
}
