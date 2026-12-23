//! A local archive is a snapshot of the last complete server listing.
//! Verification reads the cache, never fetches mail or changes the sync policy.
mod recovery;
pub(super) use recovery::check_profile;
pub use super::locks::{profile_lock, sync_guard};
pub use recovery::{recover, recovery_needed};
pub(crate) use recovery::ensure_published;

use crate::config::edit;
use super::{Store, local, local_pim, sha_hex};
use crate::{
    Paths,
    config::{Account, Config, Window, account_id},
    maildir,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

pub const INVENTORY: &str = "archive.inventory";

fn inventory(acct: &Account, ids: impl Iterator<Item = i64>) -> String {
    let mut ids = ids.collect::<Vec<_>>();
    ids.sort_unstable();
    sha_hex(
        format!(
            "{:?}/{:?}/{:?}/{:?}/{ids:?}",
            acct.imap,
            acct.jmap,
            acct.receives_graph(),
            acct.identities[0].address
        )
        .as_bytes(),
    )
}

impl Store {
    pub fn indexed_count(&self, folder: i64) -> Result<usize> {
        Ok(self
            .db
            .query_row(
                "SELECT count(*) FROM messages WHERE folder_id=?1",
                [folder],
                |r| r.get::<_, i64>(0),
            )?
            .try_into()?)
    }

    pub fn record_inventory(
        &self,
        acct: &Account,
        all: bool,
        ids: impl Iterator<Item = i64>,
    ) -> Result<()> {
        let value = (all && acct.sync.exclude.is_empty() && acct.sync.headers == Window::All)
            .then(|| inventory(acct, ids));
        if self.state(&acct.name, INVENTORY)? != value {
            self.set_state(&acct.name, INVENTORY, value.as_deref())?;
        }
        Ok(())
    }
}

pub struct Verified {
    pub messages: usize,
    pub folders: usize,
    pub archive_name: String,
    pub maildir: PathBuf,
    pub calendars: Option<u32>,
    pub books: Option<u32>,
    pub proof: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Request {
    proof: String,
    calendars: Option<u32>,
    books: Option<u32>,
    folder: String,
}

impl Verified {
    pub fn folder_name(&self) -> &str {
        self.maildir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
    }

    pub fn request(&self, calendars: bool, contacts: bool) -> Request {
        Request {
            proof: self.proof.clone(),
            calendars: self.calendars.filter(|_| calendars),
            books: self.books.filter(|_| contacts),
            folder: self.folder_name().to_owned(),
        }
    }

    pub fn renamed_request(
        &self,
        paths: &Paths,
        name: &str,
        calendars: bool,
        contacts: bool,
    ) -> Result<Request> {
        let mut request = self.request(calendars, contacts);
        request.folder = name.to_owned();
        request.destination(paths, &self.maildir)?;
        Ok(request)
    }
}

impl Request {
    // Keep personal folder names out of command lines and logs. The request
    // contains a single filename and a fixed-size proof, well below PIPE_BUF.
    pub fn pipe(&self) -> std::io::Result<std::io::PipeReader> {
        let (reader, writer) = std::io::pipe()?;
        serde_json::to_writer(writer, self)?;
        Ok(reader)
    }

    pub fn read(reader: impl std::io::Read) -> Result<Self> {
        Ok(serde_json::from_reader(reader.take(4096))?)
    }

    fn destination(&self, paths: &Paths, root: &Path) -> Result<PathBuf> {
        let leaf = self.folder.as_str();
        if root.file_name().and_then(|v| v.to_str()) == Some(leaf) {
            return Ok(root.to_owned());
        }
        maildir::validate_name(leaf)?;
        let target = root.with_file_name(leaf);
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => anyhow::bail!("That folder name is already in use. Choose another name."),
        }
        local::validate_location(paths, &target)?;
        local::protect_archives(&target, &paths.mail_locations()?.1)?;
        Ok(target)
    }
}

struct Folder {
    id: i64,
    name: String,
    path: PathBuf,
}

fn snapshot(store: &Store, acct: &Account) -> Result<(usize, PathBuf, Vec<Folder>)> {
    let key = &acct.name;
    acct.require_mail()?;
    ensure!(
        acct.sync.headers == Window::All && acct.sync.exclude.is_empty(),
        "In Sync, list all messages and clear excluded folders. Let the account finish syncing."
    );
    let (total, missing, refused, partial, oversized): (i64,i64,i64,i64,i64) = store.db.query_row(
        "SELECT count(*),count(*) FILTER(WHERE m.body_state=0),count(*) FILTER(WHERE m.body_state=2),
         count(*) FILTER(WHERE m.body_state=3),count(*) FILTER(WHERE m.body_state!=1 AND m.size>?2)
         FROM folders f JOIN messages m ON m.folder_id=f.id WHERE f.account=?1",
        params![key,acct.sync.max_body_size.min(i64::MAX as u64) as i64], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    ensure!(
        missing + refused + partial == 0,
        "Of {total} messages, {missing} have only headers, {partial} have deferred attachments and {refused} are unavailable. {oversized} incomplete messages exceed the download limit. In Sync, download all messages and attachments, raise the size limit if needed and let sync finish."
    );
    ensure!(total > 0, "No messages to archive.");
    let pending: bool = store.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending p JOIN folders f ON p.folder_id=f.id WHERE f.account=?1)
         OR EXISTS(SELECT 1 FROM outbox WHERE account=?1 OR parent_account=?1 OR answer_account=?1)
         OR EXISTS(SELECT 1 FROM messages m JOIN folders f ON f.id=m.folder_id
            WHERE f.account=?1 AND (f.selectable=0 OR m.body_state!=1 OR m.file IS NULL OR m.sha256 IS NULL
            OR EXISTS(SELECT 1 FROM attachments a WHERE a.message=m.id AND a.on_server!=0)))",
        [key], |r|r.get(0))?;
    ensure!(
        !pending,
        "There are pending deliveries, outgoing messages or incomplete attachments. Finish syncing and check the Outbox."
    );
    ensure!(
        store.state(key, "mail_move")?.is_none(),
        "The Maildir is being moved."
    );
    let root = store
        .root(key)
        .join(acct.maildir_leaf())
        .canonicalize()
        .context("Open account Maildir")?;
    let mut dirs = local::folders(&root)?;
    let mut stmt = store.db.prepare(
        "SELECT id,name,remote_id FROM folders WHERE account=?1 AND selectable=1 ORDER BY id",
    )?;
    let mut rows = stmt.query([key])?;
    let mut folders = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let name: String = row.get(1)?;
        let state = store.folder_state(id)?;
        ensure!(state.uidvalidity != 0, "{name} has not finished syncing.");
        if acct.receives_graph() {
            let rid: String = row.get(2)?;
            ensure!(
                store.graph_baseline(id)?.is_none()
                    && store
                        .state(key, &format!("graph.window.{id}.{rid}"))?
                        .as_deref()
                        == Some("All")
                    && store
                        .state(key, &format!("graph.delta.{id}.{rid}"))?
                        .is_some(),
                "Graph is still listing {name}."
            );
        } else {
            let count = store.indexed_count(id)?;
            ensure!(
                count == state.server_exists as usize,
                "{name} contains {count} indexed messages. The last server listing reported {}. Sync again.",
                state.server_exists
            );
        }
        let dir = store.dir(id)?;
        let path = dir
            .canonicalize()
            .with_context(|| format!("Open folder {name}"))?;
        let display = path.strip_prefix(&root)?.iter()
            .map(|part| part.to_str().context("Invalid Maildir path"))
            .collect::<Result<Vec<_>>>()?.join("/");
        ensure!(
            dirs.remove(&display).as_ref() == Some(&path),
            "Missing or ambiguous Maildir for {name}."
        );
        folders.push(Folder {
            id,
            name: display,
            path,
        });
    }
    ensure!(
        dirs.is_empty(),
        "The Maildir contains folders outside the server index. Check those folders first."
    );
    ensure!(
        store.state(key, INVENTORY)?.as_deref()
            == Some(&inventory(acct, folders.iter().map(|f| f.id))),
        "A full folder listing is required. Include unsubscribed folders and sync again."
    );
    if acct.jmap.is_some() {
        ensure!(
            store.state(key, "jmap.membership_verified")?.is_some()
                && store.state(key, "jmap.window")?.as_deref() == Some("All"),
            "JMAP has not finished listing all messages."
        );
    }
    Ok((total.try_into()?, root, folders))
}

pub fn stamp(path: &Path, meta: &fs::Metadata) -> Result<[u64; 6]> {
    let (id, (sec, nanos)) = crate::platform::filesystem::inspect(path, meta)?;
    Ok([id.volume, id.node, id.upper, meta.len(), sec as u64, nanos as u64])
}

// Only the initial, cancellable pass reads message contents. After shutdown
// recheck the exact set of paths, index rows and inode change times.
fn audit(
    store: &Store,
    acct: &Account,
    text: &str,
    read: bool,
    mut progress: impl FnMut(usize, usize) -> bool,
) -> Result<(Verified, PathBuf, Vec<Folder>)> {
    let (total, root, folders) = snapshot(store, acct)?;
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(text.as_bytes()));
    let mut done = 0;
    for folder in &folders {
        let dir = &folder.path;
        hash.update(format!("{}:{dir:?}", folder.id));
        ensure!(
            dir.join("tmp").read_dir()?.next().is_none(),
            "Temporary files remain in {}.",
            folder.name
        );
        let mut names = HashSet::new();
        for sub in ["cur", "new"] {
            for item in dir.join(sub).read_dir()? {
                let item = item?;
                let leaf = item
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("Invalid Maildir filename"))?;
                ensure!(
                    !leaf.starts_with('.') && item.file_type()?.is_file(),
                    "Unexpected entry in {}.",
                    folder.name
                );
                names.insert(format!("{sub}/{leaf}"));
            }
        }
        // Drop each page's cursor before file I/O to let WAL checkpoints proceed.
        let mut last = 0;
        loop {
            let mut q = store.db.prepare_cached(
                "SELECT uid,id,file,sha256,flags,size FROM messages
                WHERE folder_id=?1 AND uid>?2 ORDER BY uid LIMIT 512",
            )?;
            let page = q
                .query_map(params![folder.id, last], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, u8>(4)?,
                        r.get::<_, u32>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if page.is_empty() {
                break;
            }
            for (uid, id, rel, digest, flags, size) in page {
                last = uid;
                ensure!(progress(done, total), "Verification cancelled.");
                ensure!(
                    names.remove(&rel),
                    "{} is missing the file for message {id}, or two rows share a file.",
                    folder.name
                );
                let (sub, leaf) = rel.split_once('/').context("Invalid Maildir path")?;
                let entry = maildir::Entry::parse(if sub == "cur" { "cur" } else { "new" }, leaf);
                ensure!(
                    entry.flags() == flags,
                    "Flags changed in {} for message {id}. Sync again.",
                    folder.name
                );
                let path = dir.join(&rel);
                let meta = fs::symlink_metadata(&path)?;
                ensure!(
                    meta.is_file() && meta.len() > 0,
                    "Invalid file in {} for message {id}.",
                    folder.name
                );
                // Graph reports Exchange item size, which differs from MIME length.
                ensure!(
                    entry
                        .download_checksum()
                        .is_none_or(|hash| digest.starts_with(hash))
                        && (acct.receives_graph() || size == 0 || meta.len() == u64::from(size)),
                    "Message {id} in {} differs from the original download. Fetch it again before archiving.",
                    folder.name
                );
                let before = stamp(&path, &meta)?;
                if read {
                    let mut file = crate::platform::permissions::open_regular(&path)?;
                    let mut raw = Vec::new();
                    std::io::Read::read_to_end(&mut file, &mut raw)
                        .with_context(|| format!("Read message {id} in {}", folder.name))?;
                    ensure!(
                        before == stamp(&path, &fs::symlink_metadata(&path)?)?
                            && sha_hex(&raw) == digest
                            && !crate::partial::has_placeholder(&raw),
                        "Message {id} in {} has changed, is damaged or contains a deferred attachment.",
                        folder.name
                    );
                }
                hash.update(format!(
                    "{uid}:{id}:{rel:?}:{digest}:{flags}:{:?}",
                    before
                ));
                done += 1;
            }
        }
        ensure!(
            names.is_empty(),
            "{} has {} unindexed files. Let sync finish.",
            folder.name,
            names.len()
        );
    }
    ensure!(done == total, "Mail changed while verifying. Verify again.");
    let (calendars, books): (u32, u32) = store.db.query_row(
        "SELECT (SELECT count(*) FROM calendars WHERE account=?1),
                (SELECT count(*) FROM books WHERE account=?1)",
        [&acct.name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // None means disabled. A checked service with no cached collections
    // still needs its first sync before it can become a local archive.
    let calendars = acct
        .cal
        .as_ref()
        .filter(|d| d.enabled != Some(false))
        .map(|_| calendars);
    let books = acct
        .dav
        .as_ref()
        .filter(|d| d.enabled != Some(false))
        .map(|_| books);
    let proof = format!(
        "{}:{}:{}",
        account_id(&acct.name),
        sha_hex(text.as_bytes()),
        sha_hex(&hash.finalize())
    );
    Ok((
        Verified {
            messages: done,
            folders: folders.len(),
            archive_name: acct.label().to_owned(),
            maildir: root.clone(),
            calendars,
            books,
            proof,
        },
        root,
        folders,
    ))
}

pub fn verify(
    paths: &Paths,
    key: &str,
    progress: impl FnMut(usize, usize) -> bool,
) -> Result<Verified> {
    let text = fs::read_to_string(&paths.config_file)?;
    let cfg = edit::validate_text(&text)?;
    let store = Store::open_reader(paths)?;
    Ok(audit(&store, cfg.account(key)?, &text, true, progress)?.0)
}

pub fn convert_with_sync(
    paths: &Paths,
    request: &Request,
    sync: impl FnOnce(&Account, bool, bool) -> Result<()>,
) -> Result<String> {
    let proof = &request.proof;
    let lock = profile_lock(paths)?;
    lock.try_lock()
        .context("Another Thurn process is syncing. Close it and verify again.")?;
    recovery::check_profile(paths)?;
    let text = fs::read_to_string(&paths.config_file)?;
    let cfg = edit::validate_text(&text)?;
    let (id, rest) = proof
        .split_once(':')
        .context("Invalid archive verification")?;
    ensure!(
        rest.split_once(':')
            .is_some_and(|(digest, _)| digest == sha_hex(text.as_bytes())),
        "Account settings changed. Verify again."
    );
    let acct = cfg.account(cfg.account_key(id)?)?;
    let calendars = request.calendars.is_some();
    let contacts = request.books.is_some();
    ensure!(
        !calendars || acct.cal.as_ref().is_some_and(|d| d.enabled != Some(false)),
        "Calendar sync is disabled."
    );
    ensure!(
        !contacts || acct.dav.as_ref().is_some_and(|d| d.enabled != Some(false)),
        "Contact sync is disabled."
    );
    // The old engine has stopped. Hold the profile lock but no SQLite
    // transaction across network I/O. Each provider commits its own refresh.
    if calendars || contacts {
        sync(acct, calendars, contacts)?;
        ensure!(
            fs::read_to_string(&paths.config_file)? == text,
            "Settings changed during the final sync. Verify again."
        );
    }
    let store = Store::open_index(paths, false)?;
    store.db.pragma_update(None, "synchronous", "FULL")?;
    let file = edit::ConfigEdit::lock(&paths.config_file)?;
    let pending = store.transaction(|s| {
        let pending = convert_locked(s, paths, request, &text, acct, &cfg)?;
        ensure!(
            fs::read_to_string(&file.path)? == text,
            "Account settings changed. Verify again."
        );
        s.events_changed();
        pending.record(&s.db)?;
        #[cfg(any(test, feature = "test-support"))]
        super::checkpoint("before_commit");
        Ok(pending)
    })?;
    #[cfg(any(test, feature = "test-support"))]
    super::checkpoint("after_commit");
    let warning = pending.finish(&store.db, paths, &file)
        .context("Archive conversion committed. Restart Thurn to finish it.")?;
    let mut message = format!("{} is now a local Maildir in {}.", acct.label(), pending.target.display());
    if let Some(warning) = warning {
        message.push(' ');
        message.push_str(warning);
    }
    Ok(message)
}

fn convert_locked(
    s: &Store,
    paths: &Paths,
    request: &Request,
    text: &str,
    acct: &Account,
    cfg: &Config,
) -> Result<recovery::Pending> {
    let (calendars, books) = (request.calendars, request.books);
    let key = &acct.name;
    let (checked, root, folders) = audit(s, acct, text, false, |_, _| true)?;
    ensure!(
        checked.proof == request.proof,
        "Mail or settings changed after verification. Verify again."
    );
    local::protect_archives(&root, &cfg.local)?;
    for (other, path) in paths.mail_locations()?.0 {
        if other != *key {
            ensure!(!local::overlaps(&root, &path)?, "Overlapping mail folders.");
        }
    }
    let target = request.destination(paths, &root)?;
    if target != root {
        let configured = s.root(key).join(acct.maildir_leaf());
        ensure!(
            fs::symlink_metadata(configured)?.is_dir(),
            "Cannot rename a linked Maildir."
        );
    }
    let new = uuid::Uuid::new_v4().to_string();
    ensure!(
        checked.calendars >= calendars && checked.books >= books,
        "The final sync found fewer calendars or address books. Review them and verify again."
    );
    let pending = recovery::Pending::new(key, &new, text, &root, &target)?;
    local_pim::archive_collections(s, acct, calendars.is_some(), books.is_some())?;
    for folder in folders {
        let fid = folder.id;
        s.db.execute("DELETE FROM remote_ids WHERE folder_id=?1", [fid])?;
        s.db.execute(
            "UPDATE messages SET imap_email_id=NULL,imap_thread_id=NULL
                WHERE folder_id=?1 AND (imap_email_id IS NOT NULL OR imap_thread_id IS NOT NULL)",
            [fid],
        )?;
        s.db.execute(
            "UPDATE folders SET account=?2,name=?3,dir=?4,delim='/',uidvalidity=0,highestmodseq=0,
                server_exists=0,remote_id=NULL,imap_mailbox_id=NULL,scan_mtime=0 WHERE id=?1",
            params![
                fid,
                new,
                folder.name,
                utf8(&target.join(folder.path.strip_prefix(&root)?))?
            ],
        )?;
    }
    s.db.execute(
        "DELETE FROM folders WHERE account=?1 AND selectable=0",
        [key],
    )?;
    s.db.execute("UPDATE message_marks SET account=?2 WHERE account=?1", params![key, new])?;
    s.db.execute(
        "UPDATE sent_actions SET source_account=?2 WHERE source_account=?1",
        params![key, new],
    )?;
    s.db.execute(
        "UPDATE sent_actions SET sent_account=?2 WHERE sent_account=?1",
        params![key, new],
    )?;
    s.db.execute(
        "UPDATE spam_feedback SET account=?2 WHERE account=?1",
        params![key, new],
    )?;
    // The archive and selected collections now have their own keys. Discard
    // remaining sync state and any collections the user chose not to keep.
    s.forget_account(key)?;
    s.set_state(&new, "local.path", Some(utf8(&target)?))?;
    Ok(pending)
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("Maildir path must be UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{SEEN, test_util::{RAW, archive_profile as fixture}};


    #[test]
    fn final_refresh_includes_new_collections_and_stops_on_failure() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let v = verify(&paths, "test", |_, _| true)?;
        assert_eq!((v.calendars, v.books), (Some(0), Some(0)));
        let req = v.renamed_request(&paths, "Saved", true, true)?;
        let before = fs::read(&paths.config_file)?;
        let err = convert_with_sync(&paths, &req, |acct, calendars, contacts| {
            assert!(calendars && contacts);
            let id = s.upsert_calendar(&acct.name, "cal", "Plans", "", false, false)?;
            s.put_event(id, "event", "etag", "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:late\r\nDTSTART:20270101T090000Z\r\nSUMMARY:New event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
            anyhow::bail!("contact sync failed")
        }).unwrap_err();
        assert_eq!(err.to_string(), "contact sync failed");
        assert_eq!(fs::read(&paths.config_file)?, before);
        assert!(!local_pim::has_collections(&s)?);
        assert!(v.maildir.is_dir());
        assert!(!v.maildir.with_file_name("Saved").exists());
        assert!(!v.maildir.join(local::ARCHIVE_MARKER).exists());
        convert_with_sync(&paths, &req, |acct, _, _| {
            let id = s.upsert_book(&acct.name, "book", "Friends")?;
            s.put_card(
                id,
                "card",
                "etag",
                &thurn_ical::vcard::Card::new("late", "Robin").to_string(),
            )?;
            Ok(())
        })?;
        assert_eq!(s.calendars()?[0].account, crate::config::LOCAL_PIM);
        assert!(s.events(None)?[0].data.contains("New event"));
        assert_eq!(s.books()?[0].account, crate::config::LOCAL_PIM);
        assert!(s.cards(None)?[0].data.contains("Robin"));
        Ok(())
    }

    #[test]
    fn failed_selection_or_rename_preserves_mail_and_services() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let before = fs::read(&paths.config_file)?;
        let c = s.upsert_calendar("test", "cal", "Plans", "", false, false)?;
        let b = s.upsert_book("test", "book", "People")?;
        s.put_card(b, "invalid", "etag", "not a card")?;
        let v = verify(&paths, "test", |_, _| true)?;
        for invalid in ["", "..", ".", "/other", "a/b", "trailing ", "line\nbreak"] {
            assert!(v.renamed_request(&paths, invalid, true, true).is_err());
        }
        let target = v.maildir.with_file_name("New");
        let req = v.renamed_request(&paths, "New", true, true)?;
        assert!(
            convert_with_sync(&paths, &req, |_, _, _| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("contact")
        );
        assert!(!target.exists());
        assert_eq!(s.calendars()?[0].id, c);
        assert_eq!(s.books()?[0].id, b);
        assert!(!local_pim::has_collections(&s)?);
        let req = v.renamed_request(&paths, "New", true, false)?;
        fs::create_dir(&target)?;
        assert!(convert_with_sync(&paths, &req, |_, _, _| Ok(())).is_err());
        assert!(target.read_dir()?.next().is_none());
        assert!(v.renamed_request(&paths, "New", true, false).is_err());
        fs::remove_dir(&target)?;
        s.drop_calendars("test", &[])?;
        assert!(convert_with_sync(&paths, &req, |_, _, _| Ok(())).is_err());
        assert_eq!(fs::read(&paths.config_file)?, before);
        assert!(!v.maildir.join(local::ARCHIVE_MARKER).exists());
        assert_eq!(s.folder_named("test", "INBOX")?, Some(f));
        assert_eq!(
            s.load_complete_body(s.max_message_id()?)?.as_deref(),
            Some(RAW)
        );
        Ok(())
    }

    #[test]
    fn relinking_cannot_bless_truncated_or_corrupted_mail() -> Result<()> {
        for truncate in [true, false] {
            let (_tmp, paths, s, f) = fixture(false)?;
            let entry = maildir::new_entry(0, &sha_hex(RAW), 1, SEEN);
            let mut broken = RAW.to_vec();
            if truncate {
                broken.pop();
            } else {
                *broken.last_mut().unwrap() ^= 1;
            }
            fs::write(s.dir(f)?.join(entry.rel()), broken)?;
            assert_eq!(s.relink(f)?, 1);
            assert!(verify(&paths, "test", |_, _| true).is_err());
        }
        Ok(())
    }

}
