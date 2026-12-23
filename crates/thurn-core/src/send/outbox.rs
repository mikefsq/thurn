//! Restartable delivery of scheduled messages.
use crate::compose::{Built, Draft, DraftSource};
use crate::config::{Account, Config};
use crate::platform::{filesystem, permissions};
use crate::store::{self, Store, lock_account, outbox::{CleanupStep, private_dir, staged}, sha_hex};
use crate::sync::Remote;
use crate::{Paths, maildir, send};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Expose a scheduled draft for editing only after its cancellation commits.
pub fn open_draft(store: &Store, cfg: &Config, paths: &Paths, account: &str, id: i64, raw: &[u8], reviewed_uncertain: bool) -> Result<Draft> {
    let mut d = Draft::edit_as_new(cfg, account, raw, true)?;
    let source = saved_source(account, raw);
    // Reading the shared-file manifest can fail. Do it before cancelling
    // delivery, then recheck the exact draft and sender claim under lock.
    crate::sharing::restore(paths, &mut d, &source)?;
    // Keep staged files until the release commits so a rollback can recover them.
    let (answers, uncertain) = store.release_draft(&source, id, crate::compose::draft_schedule(raw), reviewed_uncertain)?;
    d.answers = answers;
    d.send_at = None;
    if let Some(key) = uncertain
        && let Err(e) = fs::remove_dir_all(staged(&paths.data_dir.join("outbox"), account, &key))
        && e.kind() != std::io::ErrorKind::NotFound
    {
        // The release has committed. Cleanup must not prevent editing.
        log::warn!("Could not clean up released outbox files: {e}");
    }
    d.replaces = Some(source);
    Ok(d)
}

fn built_source(d: &Draft, built: &Built) -> DraftSource {
    DraftSource { account: d.account.clone(), message_id: Some(built.message_id.clone()), digest: sha_hex(&built.sent_copy) }
}

pub(super) fn save_scheduled(store: &Store, d: &Draft, built: &Built) -> Result<Option<PathBuf>> {
    let at = d.send_at.context("Choose a send time")?;
    store.save_scheduled(&built_source(d, built), at, d.answers, d.replaces.as_ref(), &built.sent_copy)
}

/// Identify which saved draft supplied the submitted bytes.
pub(crate) fn saved_source(account: &str, raw: &[u8]) -> DraftSource {
    DraftSource {
        account: account.into(),
        message_id: mail_parser::MessageParser::default()
            .parse_headers(raw)
            .and_then(|m| m.message_id().map(str::to_owned)),
        digest: sha_hex(raw),
    }
}

const RETRY_AFTER: i64 = 5 * 60;

fn stage(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = permissions::private_file().create_new(true).open(dir.join(name))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

type Notices = Vec<Result<String, String>>;

/// None means another worker holds the account lock. An empty batch means we
/// acquired the lock but had nothing to report.
/// Commit the claim before contacting the server. After a crash, the account lock allows
/// cleanup while the unresolved claim prevents resubmission.
pub(crate) async fn process(cfg: &Config, acct: &Account, paths: &Paths, network: &crate::sync::network::Network) -> Result<Option<Notices>> {
    process_jobs(cfg, acct, paths, || network.online(), send::transmit).await
}

#[cfg(test)]
async fn process_with(
    cfg: &Config,
    acct: &Account,
    paths: &Paths,
    transmit: impl AsyncFn(&Account, &Paths, &Built) -> Result<send::Route>,
) -> Result<Notices> {
    process_jobs(cfg, acct, paths, || true, transmit).await?.context("Outbox busy")
}

async fn process_jobs(
    cfg: &Config,
    acct: &Account,
    paths: &Paths,
    online: impl Fn() -> bool,
    transmit: impl AsyncFn(&Account, &Paths, &Built) -> Result<send::Route>,
) -> Result<Option<Notices>> {
    let dir = private_dir(paths)?;
    let Some(_lock) = lock_account(&dir, &acct.name)? else {
        return Ok(None);
    };
    let mut store = Store::open(paths)?;
    store.require_durability()?;
    let mut notes = Vec::new();
    if store.hold_interrupted_sends(&acct.name)? {
        notes.push(Err("Interrupted submission. Check Sent before sending another copy.".into()));
    }
    for (key, digest, state, at) in store.due_outbox(&acct.name)? {
        if !online() { break; }
        let files = staged(&dir, &acct.name, &key);
        let source = DraftSource {
            account: acct.name.clone(),
            message_id: Some(key.clone()),
            digest: digest.clone(),
        };
        let result = async {
            if state == "scheduled" {
                let Some(id) = store.source_draft(&source)? else { return Ok(()) };
                let Some(raw) = store.load_body(id)? else { return Ok(()) };
                if !store.claim(&acct.name, &key)? {
                    return Ok(());
                }
                let prepared = prepare(&mut store, cfg, paths, &source, &raw, at, &files).await;
                let (built, origin) = match prepared {
                    Ok(b) => b,
                    Err(e) => {
                        store.hold_for_review(&acct.name, &key)?;
                        if files.try_exists()? {
                            fs::remove_dir_all(&files)?;
                        }
                        return Err(e.context("Draft held for review"));
                    }
                };
                let route = match transmit(acct, paths, &built).await {
                    Ok(route) => route,
                    // Reschedule confirmed transient failures. Hold permanent refusals for
                    // review. An interrupted claim stays uncertain to prevent duplicate delivery.
                    Err(e) if send::not_sent(&e) && send::refused(&e) => {
                        if files.try_exists()? {
                            fs::remove_dir_all(&files)?;
                        }
                        store.hold_refused(&acct.name, &key)?;
                        return Err(e.context("Not sent, and trying again would fail the same way. Draft held for review"));
                    }
                    Err(e) if send::not_sent(&e) => {
                        if files.try_exists()? {
                            fs::remove_dir_all(&files)?;
                        }
                        store.retry_send(&acct.name, &key, jiff::Timestamp::now().as_second() + RETRY_AFTER)?;
                        return Err(e.context("Not sent. Trying again in five minutes"));
                    }
                    Err(e) => {
                        store.hold_uncertain(&acct.name, &key)?;
                        return Err(e.context("Delivery unconfirmed. Check the outgoing server before sending another copy"));
                    }
                };
                store.accept_send(&acct.name, &key, &format!("{route:?}"), send::files_copy(acct, route), origin.as_ref(), &built.message_id)?;
                notes.push(Ok(format!("Sent scheduled message {}", built.message_id)));
            }
            if let Some(note) = cleanup(&mut store, acct, paths, &key, &source, &files).await? {
                notes.push(Err(note));
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            notes.push(Err(format!("Outbox {key}: {e:#}")));
        }
    }
    Ok(Some(notes))
}

async fn prepare(store: &mut Store, cfg: &Config, paths: &Paths, source: &DraftSource, raw: &[u8], at: i64, files: &Path) -> Result<(Built, Option<crate::compose::MessageOrigin>)> {
    ensure!(sha_hex(raw) == source.digest, "Scheduled draft has changed");
    let mut draft = Draft::reopen_scheduled(cfg, &source.account, raw)?;
    crate::sharing::restore(paths, &mut draft, source)?;
    ensure!(
        draft.account == source.account && draft.send_at == Some(at),
        "Scheduled draft has changed"
    );
    let built = crate::sharing::build(paths, &draft).await?;
    permissions::private_dir().create(files)?;
    stage(files, "outgoing", &built.message)?;
    stage(files, "sent", &built.sent_copy)?;
    filesystem::sync_dir(files)?;
    filesystem::sync_dir(files.parent().context("Missing outbox directory")?)?;
    store.set_sent_id(source, &built.message_id)?;
    Ok((built, draft.origin))
}

/// Return a user-visible notice when a cleanup action has to be skipped.
async fn cleanup(store: &mut Store, acct: &Account, paths: &Paths, key: &str, source: &DraftSource, files: &Path) -> Result<Option<String>> {
    let (sent_id, file_copy, filed, answered, removed) = store.send_progress(&acct.name, key)?;
    if !filed {
        store.transaction(|s| {
            if file_copy {
                let (fid, _) = s.special_folder(&acct.name, "sent")?.context("Waiting for the Sent folder")?;
                let dir = s.dir(fid)?;
                // A pending copy may have been renamed with flags or a UID before indexing.
                let base = format!("{}.local", sha_hex(sent_id.as_bytes()));
                if s.find_in_folder(fid, &sent_id)?.is_none()
                    && !maildir::list(&dir)?.iter().any(|e| e.base.split(',').next() == Some(base.as_str()))
                {
                    let entry = maildir::Entry {
                        sub: "new",
                        suffix: "",
                        base,
                        info: String::new(),
                    }
                    .with_flags(store::SEEN);
                    maildir::deliver(&dir, &entry, &fs::read(files.join("sent"))?, None)?;
                }
                maildir::flush(&dir)?;
            }
            s.finish_step(&acct.name, key, CleanupStep::Filed)
        })?;
    }
    // Only filing needs the staged bytes. Later steps must tolerate a crash after unlinking.
    if files.try_exists()? {
        fs::remove_dir_all(files)?;
    }
    let flag_result = if !answered {
        store.transaction(|s| {
            let (target, id, pending) = s.answer_target(&acct.name, Some(key))?;
            match (target, id) {
                (Some(_), Some(id)) => s.set_flag(id, store::ANSWERED, true)?,
                (Some(_), None) => ensure!(!pending, "Waiting for the original reply target"),
                (None, _) => {}
            }
            s.finish_step(&acct.name, key, CleanupStep::Answered)
        })
    } else {
        Ok(())
    };
    let mut note = None;
    if !removed {
        if !remove_draft(store, acct, paths, source).await? {
            let Some((fid, _)) = store.special_folder(&acct.name, "drafts")? else {
                return Ok(None);
            };
            // After an index rebuild, wait for the draft bytes before deciding whether they match.
            let (copies, fetched) = store.draft_copies(fid, key)?;
            if store.folder_state(fid)?.uidvalidity == 0 || fetched < copies {
                return Ok(None);
            }
            // Preserve a draft edited elsewhere or still downloading. Its send has already been claimed.
            if copies > 0 {
                note = Some(format!(
                    "Drafts holds another version of the scheduled message {key}, which was sent. It was left in Drafts; check Sent before sending it."
                ));
            }
        }
        store.finish_step(&acct.name, key, CleanupStep::Removed)?;
    }
    flag_result?;
    store.forget_accepted(&acct.name, key)?;
    Ok(note)
}

/// Recheck the source after the remote request so cleanup cannot unlink a replacement.
pub(crate) async fn remove_draft(store: &mut Store, acct: &Account, paths: &Paths, source: &DraftSource) -> Result<bool> {
    ensure!(source.account == acct.name, "Draft belongs to {}", source.account);
    if store.source_draft(source)?.is_none() {
        return Ok(false);
    }
    let removed = if acct.receives_graph() {
        let mut remote = crate::graph_inbox::GraphRemote::connect(acct, paths).await?;
        remove_from(&mut remote, store, source).await
    } else if acct.is_jmap() {
        let mut remote = crate::jmap::JmapRemote::connect(acct, paths).await?;
        remove_from(&mut remote, store, source).await
    } else {
        let mut remote = crate::sync::Link::connect(acct, paths).await?;
        remove_from(&mut remote, store, source).await
    }?;
    if removed { crate::sharing::forget(paths, source); }
    Ok(removed)
}

async fn remove_from<R: Remote>(remote: &mut R, store: &mut Store, source: &DraftSource) -> Result<bool> {
    let Some(id) = store.source_draft(source)? else { return Ok(false) };
    let Some(loc) = store.location(id)? else { return Ok(false) };
    if loc.uid > 0 {
        let Some(t) = store.capture(id, R::KIND)? else { return Ok(false) };
        remote.delete_msg(&t).await?;
    }
    if store.source_draft(source)? == Some(id) {
        store.discard(id)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::{DraftSchedule, parse_addrs};
    use crate::store::outbox::next_due;
    use anyhow::bail;
    use crate::store::{FolderState, parse_header};

    fn fixture() -> (tempfile::TempDir, Paths, Config, Store, i64) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let text = r#"[[account]]
name="a"
[[account.identity]]
address="me@example.org"
[account.imap]
host="unused.invalid"
user="a"
[account.smtp]
host="unused.invalid"
save_sent="client"
[account.auth]
method="password"
password="unused"
"#;
        let cfg = toml::from_str(text).unwrap();
        let store = Store::open(&paths).unwrap();
        let drafts = store.upsert_folder("a", "Drafts", Some("/"), Some("drafts"), true).unwrap();
        (dir, paths, cfg, store, drafts)
    }

    fn draft(cfg: &Config) -> Draft {
        let mut draft = Draft::new(cfg, "a").unwrap();
        draft.to = parse_addrs("you@example.org");
        draft.body = "Keep this text".into();
        draft.send_at = Some(100);
        draft
    }

    fn index(store: &mut Store, folder: i64, raw: &[u8]) -> i64 {
        store
            .insert_headers(folder, &[parse_header(1, raw, None, raw.len() as u32, store::DRAFT)])
            .unwrap();
        store.store_body(folder, 1, raw).unwrap();
        store.uids_in(folder).unwrap()[0].0
    }

    fn register_schedule(store: &Store, d: &Draft, built: &Built) -> Result<()> {
        store.register_schedule(&built_source(d, built), d.send_at.unwrap(), d.answers, d.replaces.as_ref())
    }

    async fn process(cfg: &Config, acct: &Account, paths: &Paths) -> Result<Vec<Result<String, String>>> {
        super::process(cfg, acct, paths, &crate::sync::network::Network::new(true)).await?.context("Outbox busy")
    }

    #[tokio::test]
    async fn scheduled_share_holds_for_review_after_sharing_disabled() -> Result<()> {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let mut d = draft(&cfg);
        let settings = crate::sharing::Settings {
            name:"Tests".into(),
            enabled: true, access_key: "testing".into(), bucket: "bucket".into(),
            ..Default::default()
        };
        crate::sharing::Accounts::save(&paths, settings.clone(), "local")?;
        crate::sharing::Accounts::set_rule(&paths, "a", crate::sharing::Rule {
            storage:settings.id.clone(), mode:crate::sharing::Mode::Automatic, ..crate::sharing::Rule::off()
        })?;
        let file = paths.data_dir.join("proposal.pdf");
        fs::write(&file, b"private data")?;
        d.shared.push(crate::sharing::Pending::snapshot(&paths, &settings, &file)?);
        let raw = fs::read(send::postpone(&store, &d)?.unwrap())?;
        drop(d);
        fs::remove_file(file)?;
        let id = index(&mut store, folder, &raw);
        let manifest = fs::read_dir(paths.data_dir.join("shared-drafts"))?
            .next().unwrap()?.path().join("manifest");
        let contents = fs::read(&manifest)?;
        fs::remove_file(&manifest)?;
        assert!(open_draft(&store, &cfg, &paths, "a", id, &raw, false).is_err());
        assert_eq!(store.scheduled_messages()?, [id]);
        fs::write(&manifest, b"invalid")?;
        assert!(open_draft(&store, &cfg, &paths, "a", id, &raw, false).is_err());
        assert_eq!(store.row(id)?.unwrap().draft_schedule, Some(DraftSchedule::Scheduled(100)));
        fs::write(&manifest, contents)?;
        crate::sharing::Accounts::remove(&paths, &settings.id)?;
        let reports = process_with(&cfg, &cfg.accounts[0], &paths,
            async |_: &Account, _: &Paths, _: &Built| panic!("must not submit without the shared file")
        ).await?;
        assert!(reports[0].as_ref().is_err_and(|s| s.contains("File sharing is disabled")));
        let reopened = open_draft(&store, &cfg, &paths, "a", id, &raw, false)?;
        assert_eq!(reopened.shared[0].name(), "proposal.pdf");
        assert!(reopened.unresolved.is_empty());
        Ok(())
    }

    #[test]
    fn wakeup_tracks_send_time_retry_and_recovery() {
        let (_dir, _, cfg, store, _) = fixture();
        let d = draft(&cfg);
        let built = d.build_unchecked().unwrap();
        assert_eq!(next_due(&store, "a").unwrap(), None);
        register_schedule(&store, &d, &built).unwrap();
        assert_eq!(next_due(&store, "a").unwrap(), Some(100));
        assert_eq!(next_due(&store, "other").unwrap(), None);
        store.test_db().execute("UPDATE outbox SET retry_at=400", []).unwrap();
        assert_eq!(next_due(&store, "a").unwrap(), Some(400));
        for (state, due) in [("claimed", Some(0)), ("accepted", Some(0)), ("review", None), ("uncertain", None)] {
            store.test_db().execute("UPDATE outbox SET state=?1", [state]).unwrap();
            assert_eq!(next_due(&store, "a").unwrap(), due);
        }
    }

    #[test]
    fn authorization_requires_local_intent_exact_bytes_and_no_winning_claim() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let draft = draft(&cfg);
        let built = draft.build_unchecked().unwrap();
        let raw = &built.sent_copy;
        let id = index(&mut store, folder, raw);
        let status = || store.row(id).unwrap().unwrap().draft_schedule.unwrap();
        assert_eq!(status(), DraftSchedule::NeedsReview);
        register_schedule(&store, &draft, &built).unwrap();
        assert_eq!(status(), DraftSchedule::Scheduled(100));
        assert_eq!(store.scheduled_messages().unwrap(), vec![id]);
        let other = Store::open(&paths).unwrap();
        let changed = store
            .outbox_status(
                "a",
                Some(&built.message_id),
                Some("different bytes"),
                Some(DraftSchedule::Scheduled(100)),
            )
            .unwrap();
        assert_eq!(changed, Some(DraftSchedule::NeedsReview));
        assert!(other.claim("a", &built.message_id).unwrap());
        assert!(store.scheduled_messages().unwrap().is_empty());
        assert!(!store.claim("a", &built.message_id).unwrap());
        assert!(open_draft(&store, &cfg, &paths, "a", id, raw, true).is_err());
        assert_eq!(status(), DraftSchedule::Submitting);
        store.test_db().execute("UPDATE outbox SET state='uncertain'", []).unwrap();
        assert!(open_draft(&store, &cfg, &paths, "a", id, raw, false).is_err());
        let edited = open_draft(&store, &cfg, &paths, "a", id, raw, true).unwrap();
        assert_eq!(edited.send_at, None);
        assert!(edited.body.contains("Keep this text"));
        assert!(!other.claim("a", &built.message_id).unwrap());
        register_schedule(&store, &draft, &built).unwrap();
        open_draft(&store, &cfg, &paths, "a", id, raw, false).unwrap();
        assert!(!other.claim("a", &built.message_id).unwrap());
    }

    #[tokio::test]
    async fn two_workers_and_a_restart_submit_once_after_filing_fails() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let mut draft = draft(&cfg);
        let inbox = store.upsert_folder("a","INBOX",None,Some("inbox"),true).unwrap();
        let original = index(&mut store,inbox,b"Message-ID: <source@example.org>\r\n\r\nOriginal");
        draft.origin = Some(crate::compose::MessageOrigin { account:"a".into(), message_id:"source@example.org".into(), action:crate::compose::SentAction::Forward });
        let raw = fs::read(send::postpone(&store, &draft).unwrap().unwrap()).unwrap();
        let id = index(&mut store, folder, &raw);
        assert_eq!(store.row(original).unwrap().unwrap().sent_actions, 0);
        let acct = &cfg.accounts[0];
        let calls = std::cell::Cell::new(0);
        let accept = async |_: &Account, _: &Paths, built: &Built| {
            calls.set(calls.get() + 1);
            assert!(open_draft(&store, &cfg, &paths, "a", id, &raw, true).is_err());
            assert!(!built.message.windows(15).any(|s| s.eq_ignore_ascii_case(b"X-Thurn-Send-At")));
            tokio::task::yield_now().await;
            Ok(send::Route::Smtp)
        };
        let worker = || process_jobs(&cfg, acct, &paths, || true, &accept);
        let (first, second) = tokio::join!(worker(), worker());
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_ne!(first.is_none(), second.is_none(), "exactly one worker should see a busy lock");
        let notices = first.or(second).unwrap();
        assert!(
            notices
                .iter()
                .any(|n| n.as_ref().is_err_and(|e| e.contains("Waiting for the Sent folder")))
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(store.row(original).unwrap().unwrap().sent_actions, 2);
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Accepted));
        process_with(&cfg, acct, &paths, &accept).await.unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn ambiguous_graph_sends_stay_held_after_restart() {
        use crate::graph::client::{Operation, tests::after_accept};
        for status in [503, 0] {
            let (_dir, paths, cfg, mut store, folder) = fixture();
            let raw = fs::read(send::postpone(&store, &draft(&cfg)).unwrap().unwrap()).unwrap();
            let id = index(&mut store, folder, &raw);
            let calls = std::cell::Cell::new(0);
            let submit = async |_: &Account, _: &Paths, _: &Built| {
                calls.set(calls.get() + 1);
                after_accept(Operation::Post, status).await?;
                panic!("Graph submission replayed");
            };
            for _ in 0..2 {
                process_with(&cfg, &cfg.accounts[0], &paths, &submit).await.unwrap();
            }
            assert_eq!(calls.get(), 1);
            assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Uncertain));
        }
    }

    #[tokio::test]
    async fn lost_transport_acknowledgement_requires_review_and_preserves_exact_copies() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let raw = fs::read(send::postpone(&store, &draft(&cfg)).unwrap().unwrap()).unwrap();
        let id = index(&mut store, folder, &raw);
        let key = store.row(id).unwrap().unwrap().message_id.unwrap();
        let files = staged(&private_dir(&paths).unwrap(), "a", &key);
        let calls = std::cell::Cell::new(0);
        let lost_ack = async |_: &Account, _: &Paths, built: &Built| {
            calls.set(calls.get() + 1);
            assert_eq!(fs::read(files.join("outgoing")).unwrap(), built.message);
            assert_eq!(fs::read(files.join("sent")).unwrap(), built.sent_copy);
            bail!("connection closed while awaiting acceptance")
        };
        for _ in 0..2 {
            process_with(&cfg, &cfg.accounts[0], &paths, &lost_ack).await.unwrap();
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Uncertain));
        assert!(open_draft(&store, &cfg, &paths, "a", id, &raw, false).is_err());
        let edited = open_draft(&store, &cfg, &paths, "a", id, &raw, true).unwrap();
        assert!(edited.body.contains("Keep this text"));
        assert_eq!(edited.send_at, None);
        assert!(!files.exists());
    }

    #[tokio::test]
    async fn cancelled_edit_and_save_with_missing_attachment_leave_no_authorized_send() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let draft = draft(&cfg);
        let raw = fs::read(send::postpone(&store, &draft).unwrap().unwrap()).unwrap();
        let id = index(&mut store, folder, &raw);
        let mut edited = open_draft(&store, &cfg, &paths, "a", id, &raw, false).unwrap();
        edited.attachments.push(paths.data_dir.join("missing-attachment"));
        // Scheduling needs every attachment; saving keeps the text and names what's missing.
        let mut scheduled = edited.clone();
        scheduled.send_at = Some(100);
        let error = send::finish(&cfg.accounts[0], &paths, &mut store, scheduled, send::ComposeAction::Schedule)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("missing-attachment"));
        let saved = send::finish(&cfg.accounts[0], &paths, &mut store, edited.clone(), send::ComposeAction::Save)
            .await
            .unwrap();
        assert!(saved.contains("missing-attachment"), "{saved}");
        let dir = store.dir(folder).unwrap();
        let copies: Vec<_> = maildir::list(&dir).unwrap().iter().map(|e| fs::read(dir.join(e.rel())).unwrap()).collect();
        assert!(copies.iter().any(|c| crate::compose::draft_schedule(c).is_none() && String::from_utf8_lossy(c).contains("Keep this text")));
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::NeedsReview));
        assert_eq!(
            store
                .test_db()
                .query_row("SELECT count(*) FROM outbox", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn accepted_copy_survives_restart_and_cleanup_retries_without_submission() {
        let (_dir, paths, cfg, store, _) = fixture();
        let draft = draft(&cfg);
        let saved = draft.build_unchecked().unwrap();
        let outgoing = draft.build().unwrap();
        register_schedule(&store, &draft, &saved).unwrap();
        let key = &saved.message_id;
        let files = staged(&private_dir(&paths).unwrap(), "a", key);
        fs::create_dir(&files).unwrap();
        stage(&files, "sent", &outgoing.sent_copy).unwrap();
        store
                .test_db()
            .execute(
                "UPDATE outbox SET state='accepted', file_sent=1, route='Smtp', sent_id=?1",
                [&outgoing.message_id],
            )
            .unwrap();
        drop(store);
        let store = Store::open(&paths).unwrap();
        let acct = &cfg.accounts[0];
        // A missing Sent folder must allow filing to resume later.
        assert!(
            process(&cfg, acct, &paths)
                .await
                .unwrap()
                .iter()
                .any(|n| n.as_ref().is_err_and(|e| e.contains("Sent folder")))
        );
        let sent = store.upsert_folder("a", "Sent", Some("/"), Some("sent"), true).unwrap();
        process(&cfg, acct, &paths).await.unwrap();
        let entries = maildir::list(&store.dir(sent).unwrap()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            fs::read(store.dir(sent).unwrap().join(entries[0].rel())).unwrap(),
            outgoing.sent_copy
        );
        // Simulate a crash between Maildir delivery and recording the filing step.
        store.test_db().execute("UPDATE outbox SET filed=0", []).unwrap();
        let drafts = store.upsert_folder("a", "Drafts", Some("/"), Some("drafts"), true).unwrap();
        store
            .set_folder_state(
                drafts,
                FolderState {
                    uidvalidity: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        process(&cfg, acct, &paths).await.unwrap();
        assert_eq!(maildir::list(&store.dir(sent).unwrap()).unwrap().len(), 1);
        assert!(!files.exists());
        assert_eq!(
            store
                .test_db()
                .query_row("SELECT count(*) FROM outbox", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn restart_holds_unconfirmed_delivery_and_send_failure_saves_text() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let d = draft(&cfg);
        let built = d.build_unchecked().unwrap();
        index(&mut store, folder, &built.sent_copy);
        register_schedule(&store, &d, &built).unwrap();
        assert!(store.claim("a", &built.message_id).unwrap());
        process(&cfg, &cfg.accounts[0], &paths).await.unwrap();
        assert_eq!(
            store
                .test_db()
                .query_row("SELECT state FROM outbox", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "uncertain"
        );
        let mut store = store;
        let dir = store.dir(folder).unwrap();
        let mut invalid = d.clone();
        invalid.to.clear();
        send::finish(&cfg.accounts[0], &paths, &mut store, invalid, send::ComposeAction::Send)
            .await
            .unwrap_err();
        assert_eq!(maildir::list(&dir).unwrap().len(), 1);
        // A second offline attempt should update the recovery draft in place.
        let mut unsent = d.clone();
        unsent.send_at = None;
        for attempt in ["Keep this text", "Keep this text, edited"] {
            unsent.body = attempt.into();
            let err = send::finish(&cfg.accounts[0], &paths, &mut store, unsent.clone(), send::ComposeAction::Send)
                .await
                .unwrap_err();
            assert!(send::not_sent(&err), "{err:#}");
            assert!(format!("{err:#}").contains("Text kept in Drafts"), "{err:#}");
            let entries = maildir::list(&dir).unwrap();
            assert_eq!(entries.len(), 2);
            let recovery = entries.iter().find(|e| e.uid().is_none()).unwrap();
            let raw = fs::read(dir.join(recovery.rel())).unwrap();
            assert!(String::from_utf8_lossy(&raw).contains(attempt));
            assert_eq!(crate::compose::draft_schedule(&raw), None);
        }
    }

    /// Recovery drafts belong to the composing editor even when message headers match.
    #[tokio::test]
    async fn recovery_copies_belong_to_one_composition() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let dir = store.dir(folder).unwrap();
        let bodies = || -> Vec<String> {
            let mut v: Vec<String> = maildir::list(&dir)
                .unwrap()
                .iter()
                .map(|e| Draft::edit_as_new(&cfg, "a", &fs::read(dir.join(e.rel())).unwrap(), true).unwrap().body.trim().to_string())
                .collect();
            v.sort();
            v
        };
        let (mut first, mut second) = (draft(&cfg), draft(&cfg));
        first.send_at = None;
        second.send_at = None;
        assert_ne!(first.compose_id, second.compose_id);
        first.body = "first".into();
        second.body = "second".into();
        let acct = &cfg.accounts[0];
        let err = send::finish(acct, &paths, &mut store, first.clone(), send::ComposeAction::Send).await.unwrap_err();
        assert!(format!("{err:#}").contains("Text kept in Drafts"), "{err:#}");
        send::finish(acct, &paths, &mut store, second.clone(), send::ComposeAction::Save).await.unwrap();
        assert_eq!(bodies(), ["first", "second"]);
        first.body = "first, edited".into();
        send::finish(acct, &paths, &mut store, first.clone(), send::ComposeAction::Send).await.unwrap_err();
        assert_eq!(bodies(), ["first, edited", "second"]);
        // Reopening a draft must preserve its composition identity.
        let copy = maildir::list(&dir).unwrap().into_iter().find(|e| fs::read(dir.join(e.rel())).unwrap().windows(13).any(|w| w == b"first, edited")).unwrap();
        let reopened = Draft::edit_as_new(&cfg, "a", &fs::read(dir.join(copy.rel())).unwrap(), true).unwrap();
        assert_eq!(reopened.compose_id, first.compose_id);
        first.body = "first, saved".into();
        send::finish(acct, &paths, &mut store, first, send::ComposeAction::Save).await.unwrap();
        assert_eq!(bodies(), ["first, saved", "second"]);
    }

    /// Missing attachment references survive reopening and block both immediate and scheduled sends.
    #[tokio::test]
    async fn missing_attachments_survive_saving_and_block_sending() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let dir = store.dir(folder).unwrap();
        let mut d = draft(&cfg);
        d.send_at = None;
        let gone = paths.data_dir.join("report ü.pdf");
        d.attachments.push(gone.clone());
        let acct = &cfg.accounts[0];
        let saved = send::finish(acct, &paths, &mut store, d, send::ComposeAction::Save).await.unwrap();
        assert!(saved.contains("report ü.pdf"), "{saved}");
        let entry = maildir::list(&dir).unwrap().pop().unwrap();
        let raw = fs::read(dir.join(entry.rel())).unwrap();
        let reopened = Draft::edit_as_new(&cfg, "a", &raw, true).unwrap();
        assert!(reopened.attachments.is_empty());
        assert_eq!(reopened.unresolved, std::slice::from_ref(&gone));
        let err = send::finish(acct, &paths, &mut store, reopened.clone(), send::ComposeAction::Send).await.unwrap_err();
        assert!(format!("{err:#}").contains("Attach the file again"), "{err:#}");
        let mut later = reopened.clone();
        later.send_at = Some(jiff::Timestamp::now().as_second() + 3600);
        let err = send::finish(acct, &paths, &mut store, later, send::ComposeAction::Schedule).await.unwrap_err();
        assert!(format!("{err:#}").contains("Attach the file again"), "{err:#}");
        assert_eq!(maildir::list(&dir).unwrap().len(), 1);
        // A recorded path that exists is still not read, by saving or by sending.
        fs::write(&gone, b"secret pdf").unwrap();
        assert!(reopened.build().is_err());
        let saved = reopened.build_unchecked().unwrap();
        // Neither the bytes nor their base64 form ("c2VjcmV0IHBkZg") appear in the saved draft.
        let text = String::from_utf8_lossy(&saved.sent_copy);
        assert!(!text.contains("secret pdf") && !text.contains("c2VjcmV0IHBkZg"), "{text}");
        let again = Draft::edit_as_new(&cfg, "a", &saved.sent_copy, true).unwrap();
        assert_eq!(again.unresolved, std::slice::from_ref(&gone));
        // Attaching the file again is the user's choice.
        let mut attached = reopened.clone();
        attached.attachments = std::mem::take(&mut attached.unresolved);
        let built = attached.build().unwrap();
        assert!(!built.message.windows(8).any(|w| w.eq_ignore_ascii_case(b"X-Thurn-")));
        assert!(String::from_utf8_lossy(&built.message).contains("report"));
        fs::remove_file(&gone).unwrap();
        let mut removed = reopened;
        removed.unresolved.clear();
        removed.check().unwrap();
    }

    /// Preserve the draft locally and report its path if scheduling fails after the editor closes.
    #[tokio::test]
    async fn failed_schedule_keeps_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let (_other, _, cfg, _, _) = fixture();
        let mut store = Store::open(&paths).unwrap();
        let mut d = draft(&cfg);
        d.send_at = Some(jiff::Timestamp::now().as_second() + 3600);
        for action in [send::ComposeAction::Schedule, send::ComposeAction::Save] {
            let err = send::finish(&cfg.accounts[0], &paths, &mut store, d.clone(), action).await.unwrap_err();
            let kept = paths.data_dir.join("unsaved").join(format!("{}.txt", d.compose_id));
            assert!(format!("{err:#}").contains(&kept.display().to_string()), "{err:#}");
            let text = fs::read_to_string(&kept).unwrap();
            assert!(text.contains("Keep this text") && text.contains("you@example.org"), "{text}");
            fs::remove_file(kept).unwrap();
        }
    }

    /// An accepted row for `d`, as left by a submission, with a staged Sent copy.
    fn accepted(store: &Store, paths: &Paths, d: &Draft) -> (Built, PathBuf) {
        let saved = d.build_unchecked().unwrap();
        register_schedule(store, d, &saved).unwrap();
        let files = staged(&private_dir(paths).unwrap(), "a", &saved.message_id);
        fs::create_dir(&files).unwrap();
        stage(&files, "sent", &saved.sent_copy).unwrap();
        store
                .test_db()
            .execute(
                "UPDATE outbox SET state='accepted', file_sent=0, route='Smtp', sent_id=?1",
                [&saved.message_id],
            )
            .unwrap();
        (saved, files)
    }

    fn listed(store: &Store, folder: i64) {
        store
            .set_folder_state(
                folder,
                FolderState {
                    uidvalidity: 1,
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn rows(store: &Store) -> i64 {
        store.test_db().query_row("SELECT count(*) FROM outbox", [], |r| r.get(0)).unwrap()
    }

    #[tokio::test]
    #[ignore = "subprocess for retry_deadline_survives_sender_exit"]
    async fn transient_failure_in_child() -> Result<()> {
        let data_dir = PathBuf::from(std::env::var_os("THURN_OUTBOX_TEST").context("Missing test profile")?);
        let paths = Paths { config_file: data_dir.join("config.toml"), data_dir };
        let cfg = fixture().2;
        let notes = process_with(&cfg, &cfg.accounts[0], &paths,
            async |_, _, _| Err(anyhow::anyhow!("451 temporary failure").context(send::NotSent))).await?;
        assert!(matches!(notes.as_slice(), [Err(e)] if e.contains("Trying again")));
        Ok(())
    }

    #[tokio::test]
    async fn retry_deadline_survives_sender_exit() -> Result<()> {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let raw = fs::read(send::postpone(&store, &draft(&cfg))?.unwrap())?;
        let id = index(&mut store, folder, &raw);
        let key = store.row(id)?.unwrap().message_id.unwrap();
        let before = jiff::Timestamp::now().as_second();
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "send::outbox::tests::transient_failure_in_child"])
            .env("THURN_OUTBOX_TEST", &paths.data_dir).status()?;
        assert!(status.success());
        let due = next_due(&store, "a")?.unwrap();
        assert!((before + RETRY_AFTER..=jiff::Timestamp::now().as_second() + RETRY_AFTER).contains(&due));
        drop(store);
        let store = Store::open(&paths)?;
        assert_eq!(next_due(&store, "a")?, Some(due));
        assert!(!store.claim("a", &key)?);
        let calls = std::cell::Cell::new(0);
        let accept = async |_: &Account, _: &Paths, _: &Built| {
            calls.set(calls.get() + 1);
            Ok(send::Route::Smtp)
        };
        assert!(process_with(&cfg, &cfg.accounts[0], &paths, &accept).await?.is_empty());
        assert_eq!(calls.get(), 0);
        store.test_db().execute("UPDATE outbox SET retry_at=unixepoch()-1", [])?;
        process_with(&cfg, &cfg.accounts[0], &paths, &accept).await?;
        assert_eq!(calls.get(), 1);
        assert_eq!(store.row(id)?.unwrap().draft_schedule, Some(DraftSchedule::Accepted));
        Ok(())
    }

    #[tokio::test]
    async fn unsent_transmit_failure_returns_to_the_schedule_with_backoff() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let raw = fs::read(send::postpone(&store, &draft(&cfg)).unwrap().unwrap()).unwrap();
        let id = index(&mut store, folder, &raw);
        let key = store.row(id).unwrap().unwrap().message_id.unwrap();
        let files = staged(&private_dir(&paths).unwrap(), "a", &key);
        let calls = std::cell::Cell::new(0);
        let offline = async |_: &Account, _: &Paths, _: &Built| -> Result<send::Route> {
            calls.set(calls.get() + 1);
            Err(anyhow::anyhow!("could not resolve the server").context(send::NotSent))
        };
        let deferred = process_jobs(&cfg, &cfg.accounts[0], &paths, || false, &offline).await.unwrap();
        assert!(deferred.unwrap().is_empty());
        assert_eq!(calls.get(), 0);
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Scheduled(100)));
        for _ in 0..2 {
            let notes = process_with(&cfg, &cfg.accounts[0], &paths, &offline).await.unwrap();
            assert!(notes.iter().all(|n| n.as_ref().is_err_and(|e| e.contains("Trying again"))));
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Scheduled(100)));
        assert!(!files.exists());
        // A prolonged outage must never exhaust the retries for a confirmed unsent message.
        for attempt in 2..=20 {
            store.test_db().execute("UPDATE outbox SET retry_at=0", []).unwrap();
            process_with(&cfg, &cfg.accounts[0], &paths, &offline).await.unwrap();
            assert_eq!(calls.get(), attempt);
            assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Scheduled(100)));
        }
        store.test_db().execute("UPDATE outbox SET retry_at=0", []).unwrap();
        let notes = process(&cfg, &cfg.accounts[0], &paths).await.unwrap();
        assert!(notes.iter().all(|n| n.as_ref().is_err_and(|e| e.contains("Trying again"))), "{notes:?}");
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Scheduled(100)));
        store.test_db().execute("UPDATE outbox SET retry_at=0", []).unwrap();
        let accept = async |_: &Account, _: &Paths, _: &Built| Ok(send::Route::Smtp);
        process_with(&cfg, &cfg.accounts[0], &paths, &accept).await.unwrap();
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::Accepted));
    }

    /// A permanent refusal requires user review before another attempt.
    #[tokio::test]
    async fn permanent_refusal_is_held_for_review() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let raw = fs::read(send::postpone(&store, &draft(&cfg)).unwrap().unwrap()).unwrap();
        let id = index(&mut store, folder, &raw);
        let calls = std::cell::Cell::new(0);
        let rejected = async |_: &Account, _: &Paths, _: &Built| -> Result<send::Route> {
            calls.set(calls.get() + 1);
            Err(anyhow::anyhow!("550 no such user").context(send::Refused).context(send::NotSent))
        };
        let notes = process_with(&cfg, &cfg.accounts[0], &paths, &rejected).await.unwrap();
        assert!(notes.iter().all(|n| n.as_ref().is_err_and(|e| e.contains("held for review") && e.contains("550"))), "{notes:?}");
        assert_eq!(store.row(id).unwrap().unwrap().draft_schedule, Some(DraftSchedule::NeedsReview));
        process_with(&cfg, &cfg.accounts[0], &paths, &rejected).await.unwrap();
        assert_eq!(calls.get(), 1, "not tried again");
    }

    #[tokio::test]
    async fn answered_step_follows_a_moved_target_and_finishes_without_one() {
        let (_dir, paths, cfg, mut store, drafts) = fixture();
        listed(&store, drafts);
        let inbox = store.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let archive = store.upsert_folder("a", "Archive", Some("/"), Some("archive"), true).unwrap();
        listed(&store, inbox);
        listed(&store, archive);
        let original = b"Message-ID: <orig@example.org>\r\nFrom: you@example.org\r\nSubject: hi\r\n\r\nhello\r\n";
        let mut d = draft(&cfg);
        d.answers = Some(index(&mut store, inbox, original));
        let (_, files) = accepted(&store, &paths, &d);
        // Simulate a move between submission and cleanup.
        store.test_db().execute("DELETE FROM messages WHERE folder_id=?1", [inbox]).unwrap();
        let moved = index(&mut store, archive, original);
        process(&cfg, &cfg.accounts[0], &paths).await.unwrap();
        assert_eq!(rows(&store), 0);
        assert!(!files.exists());
        let flags: u8 = store.test_db().query_row("SELECT flags FROM messages WHERE id=?1", [moved], |r| r.get(0)).unwrap();
        assert_ne!(flags & store::ANSWERED, 0);
        d.answers = Some(moved);
        accepted(&store, &paths, &d);
        store.test_db().execute("DELETE FROM messages WHERE folder_id=?1", [archive]).unwrap();
        let notes = process(&cfg, &cfg.accounts[0], &paths).await.unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(rows(&store), 0);
    }

    #[tokio::test]
    async fn changed_draft_in_drafts_is_reported_and_cleanup_finishes() {
        let (_dir, paths, cfg, mut store, drafts) = fixture();
        listed(&store, drafts);
        let (saved, files) = accepted(&store, &paths, &draft(&cfg));
        let text = String::from_utf8(saved.sent_copy.clone()).unwrap();
        let edited = text.replace("Keep this text", "Edited elsewhere");
        assert_ne!(edited, text);
        let id = index(&mut store, drafts, edited.as_bytes());
        let notes = process(&cfg, &cfg.accounts[0], &paths).await.unwrap();
        assert!(notes.iter().any(|n| n.as_ref().is_err_and(|e| e.contains("another version"))), "{notes:?}");
        assert_eq!(rows(&store), 0);
        assert!(!files.exists());
        open_draft(&store, &cfg, &paths, "a", id, edited.as_bytes(), false).unwrap();
    }

    #[test]
    fn second_send_later_of_a_draft_replaces_only_a_cancellable_schedule() {
        let (_dir, paths, cfg, store, _) = fixture();
        let mut d = draft(&cfg);
        d.replaces = Some(DraftSource {
            account: "a".into(),
            message_id: Some("old@example.org".into()),
            digest: "parent".into(),
        });
        let first = d.build_unchecked().unwrap();
        store.transaction(|s| register_schedule(s, &d, &first)).unwrap();
        let second = d.build_unchecked().unwrap();
        store.transaction(|s| register_schedule(s, &d, &second)).unwrap();
        let keys = || -> Vec<String> {
            let mut q = store.test_db().prepare("SELECT draft_id FROM outbox").unwrap();
            q.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert_eq!(keys(), vec![second.message_id.clone()]);
        store.test_db().execute("UPDATE outbox SET state='claimed'", []).unwrap();
        let third = d.build_unchecked().unwrap();
        let err = store.transaction(|s| register_schedule(s, &d, &third)).unwrap_err();
        assert!(err.to_string().contains("being sent now"), "{err:#}");
        assert_eq!(keys(), vec![second.message_id.clone()]);
        store.test_db().execute("UPDATE outbox SET state='scheduled'", []).unwrap();
        store.forget_account("a").unwrap();
        assert!(keys().is_empty());
        drop(paths);
    }

    #[test]
    fn durable_steps_restore_the_connection_setting() {
        let (_dir, paths, cfg, mut store, folder) = fixture();
        let sync = |s: &Store| s.test_db().pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0)).unwrap();
        let before = sync(&store);
        assert_ne!(before, 2);
        let raw = fs::read(send::postpone(&store, &draft(&cfg)).unwrap().unwrap()).unwrap();
        assert_eq!(sync(&store), before);
        let id = index(&mut store, folder, &raw);
        open_draft(&store, &cfg, &paths, "a", id, &raw, false).unwrap();
        assert_eq!(sync(&store), before);
    }
}
