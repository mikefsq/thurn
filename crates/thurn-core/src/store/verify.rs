//! A local archive is a snapshot of the last complete server listing.
//! Verification reads the cache, never fetches mail or changes the sync policy.
mod recovery;
pub use recovery::{recover, recovery_needed};
pub(crate) use recovery::ensure_published;

use super::{Store, local, local_pim, sha_hex};
use crate::{
    Paths, accounts,
    config::{Account, Config, Window, account_id},
    maildir,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use sha2::{Digest, Sha256};
#[cfg(test)]
use crate::platform::filesystem::file_id;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

const INVENTORY: &str = "archive.inventory";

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
    pub(crate) fn indexed_count(&self, folder: i64) -> Result<usize> {
        Ok(self
            .db
            .query_row(
                "SELECT count(*) FROM messages WHERE folder_id=?1",
                [folder],
                |r| r.get::<_, i64>(0),
            )?
            .try_into()?)
    }

    pub(crate) fn record_inventory(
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

pub(crate) fn profile_lock(paths: &Paths) -> Result<fs::File> {
    crate::platform::permissions::private_dir().recursive(true).create(&paths.data_dir)?;
    Ok(crate::platform::permissions::private_file()
        .create(true)
        .truncate(false)
        .read(true)
        .open(paths.data_dir.join("mail-sync.lock"))?)
}

pub(crate) fn sync_guard(paths: &Paths, cfg: &Config) -> Result<fs::File> {
    let file = profile_lock(paths)?;
    file.try_lock_shared()
        .context("Mail archive conversion or account removal is in progress")?;
    recovery::check_profile(paths)?;
    // A second process may have read its configuration before the handoff.
    if paths.config_file.exists() {
        let roots = paths.read_mail_roots()?;
        for a in cfg.mail_accounts() {
            ensure!(
                roots.contains_key(&a.name),
                "Account changed. Reopen Thurn before syncing."
            );
        }
    }
    Ok(file)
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

fn stamp(path: &Path, meta: &fs::Metadata) -> Result<[u64; 6]> {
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
    let cfg = accounts::validate_text(&text)?;
    let store = Store::open_reader(paths)?;
    Ok(audit(&store, cfg.account(key)?, &text, true, progress)?.0)
}

pub fn convert(paths: &Paths, request: &Request) -> Result<String> {
    convert_with_sync(paths, request, |acct, calendars, contacts| {
        crate::ensure_crypto();
        crate::send::block_on(async {
            if calendars {
                crate::calendar::sync_for_archive(acct, paths)
                    .await
                    .context("Final calendar sync failed. The online account was kept.")?;
            }
            if contacts {
                crate::addressbook::sync(acct, paths)
                    .await.and_then(crate::SyncOutcome::complete)
                    .context("Final contact sync failed. The online account was kept.")?;
            }
            Ok(())
        })
    })
}

fn convert_with_sync(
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
    let cfg = accounts::validate_text(&text)?;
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
    let file = accounts::ConfigEdit::lock(&paths.config_file)?;
    let tx =
        rusqlite::Transaction::new_unchecked(&store.db, rusqlite::TransactionBehavior::Immediate)?;
    let pending = convert_locked(&store, paths, request, &text, acct, &cfg)?;
    ensure!(
        fs::read_to_string(&file.path)? == text,
        "Account settings changed. Verify again."
    );
    super::event_index::flush(&tx)?;
    pending.record(&tx)?;
    #[cfg(test)]
    super::checkpoint("before_commit");
    tx.commit()?;
    #[cfg(test)]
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
    use crate::store::{FolderState, SEEN, parse_header};

    const RAW: &[u8] = b"From: a@example.org\r\nSubject: Archive this\r\n\r\nFull text";
    fn fixture(pim: bool) -> Result<(tempfile::TempDir, Paths, Store, i64)> {
        // Local archives use canonical paths, including when TMPDIR is a symlink.
        let tmp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let paths = Paths {
            config_file: tmp.path().join("config.toml"),
            data_dir: tmp.path().join("data"),
        };
        let services = if pim {
            "[account.dav]\n[account.cal]\n"
        } else {
            ""
        };
        fs::write(
            &paths.config_file,
            format!(
                "[[account]]\nname='test'\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='localhost'\nuser='me'\n[account.auth]\nmethod='password'\n{services}"
            ),
        )?;
        let cfg = Config::load(&paths.config_file)?;
        let mut s = Store::open(&paths)?;
        let f = s.upsert_folder("test", "INBOX", Some("/"), Some("inbox"), true)?;
        s.insert_headers(f, &[parse_header(1, RAW, None, RAW.len() as u32, SEEN)])?;
        s.set_folder_state(
            f,
            FolderState {
                uidvalidity: 1,
                server_exists: 1,
                ..Default::default()
            },
        )?;
        s.record_inventory(&cfg.accounts[0], true, [f].into_iter())?;
        Ok((tmp, paths, s, f))
    }

    #[test]
    fn deletion_crash_recovery() -> Result<()> {
        if let Some(home) = std::env::var_os("THURN_TEST_DELETE_HOME") {
            let paths = Paths {
                config_file: Path::new(&home).join("config.toml"),
                data_dir: Path::new(&home).join("data"),
            };
            accounts::remove_account(&paths, "test", true)?;
            panic!("removal finished without the requested interruption");
        }
        for step in ["before_delete_commit", "marked", "renamed_for_deletion", "detached", "purged",
            "before_index_commit", "index_cleared", "delete_settings", "delete_credentials"] {
            let (tmp, paths, s, f) = fixture(true)?;
            s.store_body(f, 1, RAW)?;
            let old = fs::read_to_string(&paths.config_file)?;
            let cfg = accounts::validate_text(&old)?;
            let root = paths.mail().join("test");
            let other = s.upsert_folder("other", "INBOX", Some("/"), Some("inbox"), true)?;
            let book = s.upsert_book("test", "remote", "People")?;
            s.put_card(book, "card", "etag", "test")?;
            s.db.execute("INSERT INTO outbox(account,draft_id,digest,send_at,state)
                VALUES('test','scheduled','digest',1,'uncertain')", [])?;
            let staged = paths.data_dir.join("outbox").join(sha_hex(b"test\0scheduled"));
            fs::create_dir_all(&staged)?;
            fs::write(staged.join("copy"), RAW)?;
            fs::create_dir_all(paths.tokens())?;
            let token = paths.tokens().join("test.json");
            fs::write(&token, "fixture")?;
            let exit = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "store::verify::tests::deletion_crash_recovery"])
                .env("THURN_TEST_DELETE_HOME", tmp.path())
                .env("THURN_TEST_CRASH_AT", step)
                .env("THURN_HOME", tmp.path())
                .env("THURN_KEYRING", "0")
                .output()?;
            assert_eq!(exit.status.code(), Some(86), "{step}: {}", String::from_utf8_lossy(&exit.stderr));
            let old_rows = matches!(step, "before_delete_commit" | "marked" | "renamed_for_deletion" | "detached" | "purged" | "before_index_commit");
            assert_eq!(s.folder_named("test", "INBOX")?.is_some(), old_rows);
            assert_eq!(root.exists(), matches!(step, "before_delete_commit" | "marked"));
            assert_eq!(staged.exists(), matches!(step, "before_delete_commit" | "marked" | "renamed_for_deletion" | "detached"));
            assert_eq!(token.exists(), step != "delete_credentials");
            if step == "before_delete_commit" {
                assert!(!recovery_needed(&paths)?);
                assert_eq!(fs::read_to_string(&paths.config_file)?, old);
                let _guard = sync_guard(&paths, &cfg)?;
                continue;
            }
            assert!(recovery_needed(&paths)?);
            // Even an already open Store and old config must not start a worker.
            assert!(crate::sync::Engine::start_with_store(&cfg, &paths, std::sync::mpsc::channel().0, true, &s).is_err());
            if step != "delete_credentials" {
                assert!(Store::open(&paths).is_err());
                assert!(crate::store::maintenance::clean(&paths, |_| Ok(true)).is_err());
            }
            if step == "marked" {
                let edited = format!("{old}\n# external edit\n");
                fs::write(&paths.config_file, &edited)?;
                assert!(recover(&paths).is_err());
                assert_eq!(fs::read_to_string(&paths.config_file)?, edited);
                assert!(root.exists() && staged.exists());
                fs::write(&paths.config_file, &old)?;
                let aside = paths.data_dir.join("disconnected");
                fs::rename(paths.mail(), &aside)?;
                fs::create_dir_all(&root)?;
                fs::write(root.join("keep"), "other")?;
                assert!(recover(&paths).is_err());
                assert_eq!(fs::read_to_string(root.join("keep"))?, "other");
                fs::rename(paths.mail(), paths.data_dir.join("other-copy"))?;
                fs::rename(aside, paths.mail())?;
            }
            if matches!(step, "renamed_for_deletion" | "detached" | "purged" | "before_index_commit") {
                fs::create_dir(&root)?;
                fs::write(root.join("keep"), "other")?;
            }
            recover(&paths)?;
            assert!(recover(&paths)?.is_none());
            assert!(!recovery_needed(&paths)?);
            assert!(!token.exists() && !staged.exists());
            if matches!(step, "renamed_for_deletion" | "detached" | "purged" | "before_index_commit") {
                assert_eq!(fs::read_to_string(root.join("keep"))?, "other");
            } else {
                assert!(!root.exists());
            }
            assert!(sync_guard(&paths, &cfg).is_err());
            assert!(accounts::validate_text(&fs::read_to_string(&paths.config_file)?)?.accounts.is_empty());
            let reopened = Store::open(&paths)?;
            assert_eq!(reopened.folder_named("other", "INBOX")?, Some(other));
            assert!(reopened.folder_named("test", "INBOX")?.is_none());
            assert!(reopened.cards(None)?.is_empty());
            assert_eq!(reopened.db.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_,i64>(0))?, 0);
        }
        Ok(())
    }

    // Kill a separate process without unwinding. The test process opens
    // the real WAL and Maildir left behind, just as the next launch would.
    #[test]
    fn archive_crash_recovery() -> Result<()> {
        if let Some(home) = std::env::var_os("THURN_TEST_CRASH_HOME") {
            let paths = Paths {
                config_file: Path::new(&home).join("config.toml"),
                data_dir: Path::new(&home).join("data"),
            };
            let checked = verify(&paths, "test", |_, _| true)?;
            let request = checked.renamed_request(&paths, "Recovered", true, true)?;
            convert_with_sync(&paths, &request, |_, _, _| Ok(()))?;
            panic!("conversion finished without the requested interruption");
        }
        for step in ["before_commit", "after_commit", "marker", "rename", "settings", "credentials"] {
            let (tmp, paths, s, f) = fixture(true)?;
            s.store_body(f, 1, RAW)?;
            let id = s.max_message_id()?;
            let dir = s.dir(f)?;
            let rel = maildir::list(&dir)?[0].rel();
            let inode = file_id(&dir.join(&rel))?;
            let cal = s.upsert_calendar("test", "remote", "Calendar", "", false, false)?;
            s.put_event(cal, "event", "etag", "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20270101T090000Z\r\nSUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
            let book = s.upsert_book("test", "remote", "People")?;
            s.put_card(book, "card", "etag", &thurn_dav::vcard::Card::new("person", "Robin").to_string())?;
            fs::create_dir_all(paths.tokens())?;
            let token = paths.tokens().join("test.json");
            fs::write(&token, "fixture")?;
            let before = fs::read_to_string(&paths.config_file)?;
            let old_cfg = accounts::validate_text(&before)?;
            drop(s);
            let exit = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "store::verify::tests::archive_crash_recovery"])
                .env("THURN_TEST_CRASH_HOME", tmp.path())
                .env("THURN_TEST_CRASH_AT", step)
                .env("THURN_HOME", tmp.path())
                .env("THURN_KEYRING", "0")
                .output()?;
            assert_eq!(exit.status.code(), Some(86), "{step}: {}", String::from_utf8_lossy(&exit.stderr));
            let source = paths.mail().join("test");
            let target = paths.mail().join("Recovered");
            if step == "before_commit" {
                assert!(recover(&paths)?.is_none());
                assert_eq!(fs::read_to_string(&paths.config_file)?, before);
                assert!(token.exists() && !target.exists());
                assert!(!source.join(local::ARCHIVE_MARKER).exists());
                let s = Store::open(&paths)?;
                assert_eq!(s.dir(f)?, dir);
                assert_eq!(s.calendars()?[0].account, "test");
                assert_eq!(s.books()?[0].account, "test");
                continue;
            }
            assert!(sync_guard(&paths, &old_cfg).is_err());
            assert_eq!(token.exists(), step != "credentials");
            if step == "after_commit" {
                assert!(Store::open(&paths).is_err());
                assert!(crate::store::maintenance::clean(&paths, |_| Ok(true)).is_err());
                // Never clobber new settings or a directory created during downtime.
                let edited = format!("{before}\n# external edit\n");
                fs::write(&paths.config_file, &edited)?;
                assert!(recover(&paths).is_err());
                assert_eq!(fs::read_to_string(&paths.config_file)?, edited);
                assert!(!source.join(local::ARCHIVE_MARKER).exists());
                fs::write(&paths.config_file, &before)?;
                fs::create_dir(&target)?;
                fs::write(target.join("keep"), "other")?;
                assert!(recover(&paths).is_err());
                assert_eq!(fs::read_to_string(target.join("keep"))?, "other");
                assert!(token.exists());
                fs::rename(&target, paths.mail().join("other"))?;
            }
            if step == "rename" {
                fs::rename(&target, &source)?;
                fs::create_dir(&target)?;
                fs::rename(&source, paths.mail().join("disconnected"))?;
                assert!(recover(&paths).is_err());
                assert!(!target.join(local::ARCHIVE_MARKER).exists());
                fs::remove_dir(&target)?;
                fs::rename(paths.mail().join("disconnected"), &target)?;
            }
            recover(&paths)?;
            assert!(recover(&paths)?.is_none());
            let cfg = Config::load(&paths.config_file)?;
            assert!(cfg.accounts.is_empty() && cfg.local.len() == 1);
            assert_eq!(cfg.local[0].path, target);
            assert_eq!(fs::read_to_string(target.join(local::ARCHIVE_MARKER))?, cfg.local[0].name);
            assert!(!source.exists() && !token.exists());
            let s = Store::open(&paths)?;
            let _guard = sync_guard(&paths, &cfg)?;
            assert_eq!(s.folder_named(&cfg.local[0].name, "INBOX")?, Some(f));
            assert_eq!(file_id(&s.dir(f)?.join(&rel))?, inode);
            assert_eq!(s.load_complete_body(id)?.as_deref(), Some(RAW));
            assert_eq!(s.events(None)?.len(), 1);
            assert_eq!(s.cards(None)?.len(), 1);
            assert_eq!(s.calendars()?[0].account, crate::config::LOCAL_PIM);
            assert_eq!(s.books()?[0].account, crate::config::LOCAL_PIM);
            assert_eq!(s.db.query_row("SELECT count(*) FROM pending_conversions", [], |r| r.get::<_,i64>(0))?, 0);
        }
        Ok(())
    }

    #[test]
    fn published_archive_is_usable_while_credential_cleanup_waits() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let id = s.max_message_id()?;
        let checked = verify(&paths, "test", |_, _| true)?;
        assert!(!recovery_needed(&paths)?);
        // An inaccessible token directory produces the same retry as a locked keyring.
        fs::write(paths.tokens(), "unavailable")?;
        let notice = convert(&paths, &checked.request(false, false))?;
        assert!(notice.contains("db clean"));
        assert!(recovery_needed(&paths)?);
        let cfg = Config::load(&paths.config_file)?;
        assert_eq!(cfg.local[0].path, checked.maildir);
        let guard = sync_guard(&paths, &cfg)?;
        let reopened = Store::open(&paths)?;
        assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
        fs::remove_file(paths.tokens())?;
        fs::create_dir_all(paths.tokens())?;
        let token = paths.tokens().join("test.json");
        fs::write(&token, "fixture")?;
        recover(&paths)?;
        assert!(token.exists());
        drop(guard);
        recover(&paths)?;
        assert!(!token.exists());
        assert!(!recovery_needed(&paths)?);
        assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
        Ok(())
    }

    #[test]
    fn live_rename_preserves_index_and_future_delivery() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let id = s.max_message_id()?;
        let initial = verify(&paths, "test", |_, _| true)?;
        let root = &initial.maildir;
        let old = s.dir(f)?;
        let inode = file_id(&old)?;
        let before = fs::read(&paths.config_file)?;
        fs::create_dir(root.with_file_name("In use"))?;
        for invalid in ["", "../outside", "a/b", "In use", " bad", ".", ".."] {
            assert!(Store::rename_maildir(&paths, "test", root, invalid).is_err());
        }
        assert_eq!(fs::read(&paths.config_file)?, before);
        let dest = Store::rename_maildir(&paths, "test", root, "Personal mail")?;
        assert!(!root.exists());
        assert_eq!(s.dir(f)?, dest.join("INBOX"));
        assert_eq!(file_id(&s.dir(f)?)?, inode);
        assert_eq!(s.load_complete_body(id)?.as_deref(), Some(RAW));
        assert!(convert(&paths, &initial.request(false, false)).is_err());
        let cfg = Config::load(&paths.config_file)?;
        assert_eq!(cfg.accounts[0].name, "test");
        assert_eq!(cfg.accounts[0].label(), "test");
        assert_eq!(
            cfg.accounts[0].maildir_name.as_deref(),
            Some("Personal mail")
        );
        let child = s.upsert_folder("test", "Saved/Work", Some("/"), None, true)?;
        assert_eq!(s.dir(child)?, dest.join("Saved/Work"));
        s.set_folder_remote(child, "box")?;
        s.rename_jmap_folders("test", &std::collections::HashMap::from([("box", "Filed")]))?;
        assert_eq!(s.dir(child)?, dest.join("Filed"));
        assert!(!root.exists());
        let next = Store::rename_maildir(&paths, "test", &dest, "Renamed")?;
        let other = paths.data_dir.join("other");
        accounts::update(
            &paths.config_file,
            "test",
            &[(
                vec!["mail_dir"],
                accounts::Value::Str(other.display().to_string()),
            )],
        )?;
        assert!(Store::rename_maildir(&paths, "test", &next, "Again").is_err());
        let reopened = Store::open(&paths)?;
        assert_eq!(reopened.dir(f)?, other.join("Renamed/INBOX"));
        assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
        assert!(!next.exists());
        accounts::remove_account(&paths, "test", true)?;
        assert!(!other.join("Renamed").exists());
        Ok(())
    }

    #[test]
    fn restore_renamed_maildir_on_a_fresh_profile() -> Result<()> {
        let (tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let old = paths.mail().join("test");
        let source = Store::rename_maildir(&paths, "test", &old, "Work mail")?;
        let backup = tmp.path().join("settings.age");
        accounts::export(&paths, &backup, "fixture")?;
        let fresh = Paths {
            config_file: tmp.path().join("fresh/config.toml"),
            data_dir: tmp.path().join("fresh/data"),
        };
        let dest = fresh.mail().join("Work mail");
        accounts::import(&fresh, &backup, "fixture", false)?;
        assert!(dest.is_dir());
        #[cfg(unix)]
        assert_eq!(crate::platform::permissions::mode(&fs::metadata(&dest)?) & 0o077, 0);
        assert!(!fresh.mail().join("test").exists());
        let restored = Store::open(&fresh)?;
        let inbox = restored.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
        assert_eq!(restored.dir(inbox)?, dest.join("INBOX"));
        assert!(maildir::intact(&restored.dir(inbox)?));
        assert!(maildir::list(&restored.dir(inbox)?)?.is_empty());
        let inode = file_id(&dest)?;
        accounts::import(&fresh, &backup, "fixture", true)?;
        assert_eq!(file_id(&dest)?, inode);
        assert_eq!(Store::open(&fresh)?.dir(inbox)?, dest.join("INBOX"));

        // A disconnected volume must not become an empty replacement cache.
        fs::rename(&dest, dest.with_file_name("offline"))?;
        assert!(accounts::import(&fresh, &backup, "fixture", true).is_err());
        assert!(Store::open(&fresh).is_err());
        assert!(!dest.exists());
        assert!(source.join("INBOX").exists());
        Ok(())
    }

    #[test]
    fn restore_named_maildir_checks_ownership_and_custom_parent() -> Result<()> {
        let (tmp, paths, _s, _f) = fixture(false)?;
        let parent = tmp.path().join("custom");
        let dest = parent.join("Work mail");
        let config = fs::read_to_string(&paths.config_file)?.replace(
            "name='test'",
            &format!("name='test'\nmaildir_name='Work mail'\nmail_dir='{}'", parent.display()),
        );
        fs::write(&paths.config_file, config)?;
        let backup = tmp.path().join("settings.age");
        accounts::export(&paths, &backup, "fixture")?;
        let fresh = Paths {
            config_file: tmp.path().join("fresh/config.toml"),
            data_dir: tmp.path().join("fresh/data"),
        };
        fs::create_dir_all(&dest)?;
        fs::write(dest.join("keep"), RAW)?;
        assert!(accounts::import(&fresh, &backup, "fixture", false).is_err());
        assert_eq!(fs::read(dest.join("keep"))?, RAW);
        assert!(!fresh.config_file.exists());
        let other = parent.join("other");
        fs::rename(&dest, &other)?;
        crate::platform::filesystem::test_link_dir(&other, &dest)?;
        assert!(accounts::import(&fresh, &backup, "fixture", false).is_err());
        #[cfg(unix)]
        fs::remove_file(&dest)?;
        #[cfg(windows)]
        fs::remove_dir(&dest)?;
        accounts::import(&fresh, &backup, "fixture", false)?;
        let restored = Store::open(&fresh)?;
        let f = restored.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
        assert_eq!(restored.dir(f)?, dest.join("INBOX"));
        assert!(!fresh.mail().join("Work mail").exists());
        Ok(())
    }

    #[test]
    fn renamed_maildir_survives_restart_and_conversion() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let old = s.dir(f)?.parent().unwrap().to_owned();
        let dest = Store::rename_maildir(&paths, "test", &old, "Work")?;
        // Simulate interruption either side of the physical rename.
        for moved in [false, true] {
            s.set_state("test", "maildir_name", None)?;
            s.db.execute("UPDATE folders SET dir='test/INBOX' WHERE id=?1", [f])?;
            if !moved {
                fs::rename(&dest, &old)?;
            }
            assert_eq!(Store::open(&paths)?.dir(f)?, dest.join("INBOX"));
            assert!(!old.exists());
        }
        let v = verify(&paths, "test", |_, _| true)?;
        assert_eq!(v.maildir, dest);
        convert(&paths, &v.request(false, false))?;
        assert_eq!(Config::load(&paths.config_file)?.local[0].path, dest);
        Ok(())
    }

    #[test]
    fn removing_account_clears_index_without_deleting_files() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let id = s.max_message_id()?;
        let path = s.dir(f)?.join(maildir::list(&s.dir(f)?)?[0].rel());
        let c = s.upsert_calendar("test", "/calendar", "Test", "", false, false)?;
        s.put_event(c, "event", "etag", "event")?;
        let b = s.upsert_book("test", "/book", "Test")?;
        s.put_card(b, "card", "etag", "card")?;
        local_pim::create_calendar(&paths, "Personal", "")?;
        local_pim::create_book(&paths, "Personal")?;
        s.db.execute_batch("
            INSERT INTO spam_feedback(account,digest,spam) VALUES('test','digest',1);
            INSERT INTO invite_sources VALUES('file.ics','test','message',1,'digest');
            INSERT INTO applied(file) VALUES('file.ics');
            INSERT INTO calendar_log(at,direction,outcome,method,account,uid,summary,people,detail)
                VALUES(0,'in','ok','REQUEST','test','uid','event','person','note');
            INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('test','due','a',0,'scheduled');
            INSERT INTO outbox(account,draft_id,digest,send_at,state,parent_account,parent_digest,answer_account,answer_id)
                VALUES('other','other-draft','b',0,'scheduled','test','a','test','id');
            INSERT INTO sent_actions(sent_account,sent_id,source_account,source_id,kind)
                VALUES('other','sent','test','original',1);
        ")?;
        let mut other = Store::open(&paths)?;
        let old = other.upsert_folder("retained", "INBOX", None, Some("inbox"), true)?;
        other.insert_headers(old, &[parse_header(1, RAW, None, RAW.len() as u32, SEEN)])?;
        other.store_body(old, 1, RAW)?;
        let cfg = Config::load(&paths.config_file)?;
        let scope: Vec<_> = s.configured_folders(&cfg)?.iter().map(|f| f.id).collect();
        assert_eq!(scope, vec![f]);
        assert_eq!(s.search("subject:Archive", Some(&scope), 1)?[0].id, id);
        fs::create_dir_all(paths.tokens())?;
        let token = paths.tokens().join("test.json");
        fs::write(&token, "fixture")?;
        let guard = sync_guard(&paths, &cfg)?;
        assert!(accounts::remove_account(&paths, "test", false).is_err());
        drop(guard);
        // Even a failure late in the transaction must roll back earlier deletes.
        s.db.execute_batch("CREATE TRIGGER fail_removal BEFORE DELETE ON folders BEGIN SELECT RAISE(ABORT,'test rollback'); END;")?;
        assert!(accounts::remove_account(&paths, "test", false).is_err());
        assert!(Config::load(&paths.config_file)?.account("test").is_ok());
        assert_eq!(s.events(Some(c))?.len(), 1);
        s.db.execute_batch("DROP TRIGGER fail_removal")?;

        assert!(token.exists());
        let (remaining, _, warning) = accounts::remove_account(&paths, "test", false)?;
        assert!(warning.is_none() && !token.exists());
        assert_eq!(fs::read(path)?, RAW);
        assert!(s.configured_folders(&remaining)?.is_empty());
        assert!(s.row(id)?.is_none());
        assert!(s.cards(Some(b))?.is_empty() && s.events(Some(c))?.is_empty());
        assert_eq!(s.books()?.len(), 1);
        assert_eq!(s.calendars()?.len(), 1);
        assert_eq!(s.search("subject:Archive", None, 10)?.len(), 1);
        assert_eq!(s.search("Archive", None, 10)?[0].folder_id, old);
        for table in [
            "folders",
            "account_state",
            "calendars",
            "books",
            "invite_sources",
            "calendar_log",
            "spam_feedback",
            "outbox",
        ] {
            let sql = format!("SELECT count(*) FROM {table} WHERE account='test'");
            assert_eq!(
                s.db.query_row(&sql, [], |r| r.get::<_, i64>(0))?,
                0,
                "{table}"
            );
        }
        assert!(s.db.query_row(
            "SELECT
            NOT EXISTS(SELECT 1 FROM folder_revisions WHERE folder=?1)
            AND NOT EXISTS(SELECT 1 FROM applied WHERE file='file.ics')
            AND NOT EXISTS(SELECT 1 FROM sent_actions)
            AND EXISTS(SELECT 1 FROM outbox WHERE account='other' AND state='scheduled'
                AND parent_account IS NULL AND answer_account IS NULL)
            AND NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [f],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn deleting_an_incomplete_cache_preserves_local_archives() -> Result<()> {
        let (_tmp, paths, store, folder) = fixture(false)?;
        let cache = store.dir(folder)?;
        assert!(cache.is_dir());
        let archive = paths.data_dir.join("saved");
        maildir::create(&archive)?;
        let file = archive.join("new/original");
        fs::write(&file, RAW)?;
        accounts::add_local(&paths, "Saved", &archive)?;
        assert!(verify(&paths, "test", |_, _| true).is_err());

        accounts::remove_account(&paths, "test", true)?;
        let cfg = Config::load(&paths.config_file)?;
        assert!(cfg.accounts.is_empty());
        assert!(!cache.exists());
        assert_eq!(cfg.local[0].path, archive);
        assert_eq!(fs::read(file)?, RAW);
        Ok(())
    }

    #[test]
    fn converts_in_place_and_replaces_the_online_account() -> Result<()> {
        for pim in [false, true] {
            let (_tmp, paths, s, f) = fixture(pim)?;
            let sub = s.upsert_folder("test", "Parent/Child", Some("/"), None, true)?;
            s.set_folder_state(
                sub,
                FolderState {
                    uidvalidity: 1,
                    ..Default::default()
                },
            )?;
            let cfg = Config::load(&paths.config_file)?;
            s.record_inventory(&cfg.accounts[0], true, [f, sub].into_iter())?;
            s.store_body(f, 1, RAW)?;
            let id = s.max_message_id()?;
            let path = s.dir(f)?.join(maildir::list(&s.dir(f)?)?[0].rel());
            let before = stamp(&path, &fs::metadata(&path)?)?;
            let v = verify(&paths, "test", |_, _| true)?;
            assert_eq!((v.messages, v.folders), (1, 2));
            fs::create_dir_all(paths.tokens())?;
            let token = paths.tokens().join("test.graph-m.json");
            let other = paths.tokens().join("other.json");
            fs::write(&token, "fixture")?;
            fs::write(&other, "keep")?;
            let guard = sync_guard(&paths, &cfg)?;
            assert!(convert(&paths, &v.request(true, true)).is_err());
            assert!(token.exists());
            drop(guard);
            convert(&paths, &v.request(false, false))?;
            assert!(!token.exists());
            assert!(other.exists());
            assert!(sync_guard(&paths, &cfg).is_err());
            let cfg = Config::load(&paths.config_file)?;
            assert!(cfg.accounts.is_empty());
            assert_eq!(cfg.account_label(&cfg.local[0].name), "test");
            assert_eq!(cfg.mail_accounts().count(), 0);
            let local = &cfg.local[0];
            let store = Store::open(&paths)?;
            store.scan_local(local)?;
            assert_eq!(store.folder_named(&local.name, "INBOX")?, Some(f));
            assert_eq!(store.folder_named(&local.name, "Parent/Child")?, Some(sub));
            assert_eq!(store.max_message_id()?, id);
            let (dir, _, rel) = store.local_message(local, id)?;
            assert_eq!(dir.join(rel), path);
            assert_eq!(stamp(&path, &fs::metadata(&path)?)?, before);
            assert_eq!(maildir::list(&dir)?[0].flags(), SEEN);
            accounts::remove_account(&paths, &local.name, true)?;
            assert_eq!(fs::read(&path)?, RAW);
        }
        Ok(())
    }

    #[test]
    fn rename_and_choose_local_collections_independently() -> Result<()> {
        use crate::{addressbook, calendar, config::LOCAL_PIM};
        for (calendars, contacts) in [(true, true), (true, false), (false, true), (false, false)] {
            let (_tmp, paths, s, f) = fixture(true)?;
            s.store_body(f, 1, RAW)?;
            let entry = maildir::list(&s.dir(f)?)?[0].rel();
            let inode = file_id(&s.dir(f)?.join(&entry))?;
            let c = s.upsert_calendar(
                "test",
                "https://example.org/home",
                "Personal",
                "#aabbcc",
                true,
                true,
            )?;
            s.put_event(c,"event","etag","BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20270101T090000Z\r\nSUMMARY:Lunch\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
            s.put_event(c,"task","etag","BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:two\r\nSUMMARY:Shop\r\nEND:VTODO\r\nEND:VCALENDAR\r\n")?;
            let b = s.upsert_book("test", "https://example.org/people", "People")?;
            s.put_card(
                b,
                "robin",
                "etag",
                &thurn_dav::vcard::Card::new("person", "Robin").to_string(),
            )?;
            let mut group = thurn_dav::vcard::Card::new_group("group", "Friends");
            group.set_members(&["person".to_owned()]);
            s.put_card(b, "group", "etag", &group.to_string())?;
            local_pim::create_book(&paths, "People")?;
            local_pim::create_calendar(&paths, "Personal", "")?;
            s.upsert_book("unrelated", "abc", "Other")?;
            s.upsert_calendar("unrelated", "xyz", "Other", "", false, false)?;
            let v = verify(&paths, "test", |_, _| true)?;
            assert_eq!((v.calendars, v.books), (Some(1), Some(1)));
            let request = v.renamed_request(&paths, "Mail 2026", calendars, contacts)?;
            let target = v.maildir.with_file_name("Mail 2026");
            let mut called = false;
            convert_with_sync(
                &paths,
                &Request::read(request.pipe()?)?,
                |acct, cal, cards| {
                    assert_eq!(acct.name, "test");
                    assert_eq!((cal, cards), (calendars, contacts));
                    called = true;
                    Ok(())
                },
            )?;
            assert_eq!(called, calendars || contacts);
            let cfg = Config::load(&paths.config_file)?;
            assert!(cfg.accounts.is_empty());
            assert_eq!(cfg.local[0].path, target);
            assert_eq!(cfg.account_label(&cfg.local[0].name), "test");
            assert!(!v.maildir.exists());
            assert!(target.join(local::ARCHIVE_MARKER).exists());
            let store = Store::open(&paths)?;
            store.scan_local(&cfg.local[0])?;
            let (dir, _, rel) = store.local_message(&cfg.local[0], s.max_message_id()?)?;
            assert!(dir.starts_with(&target));
            assert_eq!(file_id(&dir.join(&rel))?, inode);
            assert_eq!(fs::read(dir.join(rel))?, RAW);
            let cals = calendar::visible_calendars(&store, &cfg)?;
            let books = addressbook::books(&store, &cfg)?;
            assert_eq!(cals.len(), 1 + usize::from(calendars));
            assert_eq!(books.len(), 1 + usize::from(contacts));
            assert!(!store.books()?.iter().any(|b| b.account == "test"));
            assert!(!store.calendars()?.iter().any(|c| c.account == "test"));
            assert!(store.books()?.iter().any(|b| b.account == "unrelated"));
            assert!(store.calendars()?.iter().any(|c| c.account == "unrelated"));
            if calendars {
                let cal = cals.iter().find(|c| c.name == "Personal (test)").unwrap();
                assert!(cal.is_local() && !cal.readonly && !cal.delegated && cal.has_tasks());
                assert_eq!(cal.color, "#aabbcc");
                let items = calendar::objects_in(&store, Some(cal.id))?;
                assert_eq!(items.len(), 2);
                assert_eq!(calendar::tasks(&items).len(), 1);
                assert!(calendar::export_ics(&store, cal)?.contains("RRULE:FREQ=WEEKLY"));
                let task = items
                    .iter()
                    .find(|i| i.ical.children_named("VTODO").next().is_some())
                    .unwrap();
                crate::send::block_on(calendar::set_task_done(
                    &cfg.pim_account(LOCAL_PIM)?,
                    &paths,
                    cal,
                    task,
                    "two",
                    true,
                ))?;
            }
            if contacts {
                let book = books.iter().find(|b| b.name == "People (test)").unwrap();
                assert_eq!(book.account, LOCAL_PIM);
                let cards = addressbook::entries(&store, std::slice::from_ref(book))?;
                assert_eq!(cards.len(), 2);
                assert!(cards.iter().any(|e| e.card.members() == ["person"]));
                let e = cards.iter().find(|e| e.card.uid() == "person").unwrap();
                let mut card = e.card.clone();
                card.set_text("FN", "Alex");
                local_pim::save_card(&paths, book, Some(e), &card)?;
            }
        }
        Ok(())
    }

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
                &thurn_dav::vcard::Card::new("late", "Robin").to_string(),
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
    #[ignore = "requires the local Radicale test server"]
    fn final_sync_from_radicale_before_conversion() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let mut text = fs::read_to_string(&paths.config_file)?;
        for service in ["cal", "dav"] {
            text.push_str(&format!(
                "[account.{service}]\nurl='http://127.0.0.1:31232/'\nuser='test'\npassword='pass'\n"
            ));
        }
        fs::write(&paths.config_file, text)?;
        let v = verify(&paths, "test", |_, _| true)?;
        assert_eq!((v.calendars, v.books), (Some(0), Some(0)));
        convert(&paths, &v.request(true, true))?;
        assert!(
            s.calendars()?
                .iter()
                .any(|c| c.account == crate::config::LOCAL_PIM)
        );
        assert!(
            s.books()?
                .iter()
                .any(|b| b.account == crate::config::LOCAL_PIM)
        );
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

    #[test]
    fn old_settings_cannot_reclaim_a_converted_archive() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        let before = fs::read(&paths.config_file)?;
        let backup = paths.data_dir.join("before.age");
        accounts::export(&paths, &backup, "fixture")?;
        s.store_body(f, 1, RAW)?;
        let dir = s.dir(f)?;
        let file = dir.join(maildir::list(&dir)?[0].rel());
        convert(
            &paths,
            &verify(&paths, "test", |_, _| true)?.request(true, true),
        )?;
        let after = fs::read(&paths.config_file)?;
        assert!(accounts::import(&paths, &backup, "fixture", true).is_err());
        assert_eq!(fs::read(&paths.config_file)?, after);
        fs::write(&paths.config_file, before)?;
        assert!(accounts::remove_account(&paths, "test", true).is_err());
        assert!(Store::open(&paths).is_err());
        assert_eq!(fs::read(&file)?, RAW);
        Ok(())
    }

    #[test]
    fn incomplete_or_changed_cache_never_converts() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        let before = fs::read(&paths.config_file)?;
        let check = || verify(&paths, "test", |_, _| true);
        assert!(
            check()
                .err()
                .unwrap()
                .to_string()
                .contains("1 have only headers")
        );
        s.mark_body_unavailable(f, &[1])?;
        assert!(
            check()
                .err()
                .unwrap()
                .to_string()
                .contains("1 are unavailable")
        );
        s.store_partial(f, 1, b"Subject: partial\r\n\r\ntext")?;
        assert!(
            check()
                .err()
                .unwrap()
                .to_string()
                .contains("1 have deferred")
        );
        assert_eq!(s.partial_downloads(f, None, 1000, 1)?.len(), 1);
        s.store_body(f, 1, RAW)?;
        assert!(verify(&paths, "test", |_, _| false).is_err());
        let proof = check()?.request(true, true);
        let dir = s.dir(f)?;
        let path = dir.join(maildir::list(&dir)?[0].rel());
        let extra = dir.join("new/extra");
        fs::write(&extra, RAW)?;
        assert!(check().is_err());
        fs::remove_file(extra)?;
        fs::write(&path, b"corrupt")?;
        assert!(check().is_err());
        assert!(convert(&paths, &proof).is_err());
        fs::remove_file(path)?;
        assert!(check().is_err());
        assert_eq!(fs::read(&paths.config_file)?, before);
        assert_eq!(s.folder_named("test", "INBOX")?, Some(f));
        Ok(())
    }

    #[test]
    fn remote_protocols_require_a_finished_listing_and_drop_server_ids() -> Result<()> {
        for graph in [true, false] {
            let (_tmp, paths, s, f) = fixture(false)?;
            let auth = if graph {
                "[account.graph]\nreceive=true\n[account.auth]\nmethod='oauth2'\nprovider='microsoft'"
            } else {
                "[account.jmap]\nurl='https://example.org'\nuser='me'\n[account.auth]\nmethod='password'"
            };
            fs::write(
                &paths.config_file,
                format!(
                    "[[account]]\nname='test'\n[[account.identity]]\naddress='me@example.org'\n{auth}"
                ),
            )?;
            let cfg = Config::load(&paths.config_file)?;
            s.record_inventory(&cfg.accounts[0], true, [f].into_iter())?;
            s.set_folder_remote(f, "box")?;
            s.db.execute(
                "INSERT INTO remote_ids(folder_id,uid,rid) VALUES(?1,1,'remote')",
                [f],
            )?;
            s.store_body(f, 1, RAW)?;
            assert!(verify(&paths, "test", |_, _| true).is_err());
            if graph {
                s.set_state("test", &format!("graph.window.{f}.box"), Some("All"))?;
                s.set_state("test", &format!("graph.delta.{f}.box"), Some("cursor"))?;
            } else {
                s.set_state("test", "jmap.window", Some("All"))?;
                s.set_state("test", "jmap.membership_verified", Some("1"))?;
            }
            let verified = verify(&paths, "test", |_, _| true)?;
            convert(&paths, &verified.request(true, true))?;
            assert!(s.rid_for(f, 1)?.is_none());
            assert_eq!(
                s.load_complete_body(s.max_message_id()?)?.as_deref(),
                Some(RAW)
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_stale_inventory_and_pending_work() -> Result<()> {
        let (_tmp, paths, s, f) = fixture(false)?;
        s.store_body(f, 1, RAW)?;
        let check = || verify(&paths, "test", |_, _| true);
        let proof = check()?.request(true, true);
        s.db.execute("UPDATE folders SET server_exists=2", [])?;
        assert!(check().is_err());
        s.db.execute("UPDATE folders SET server_exists=1", [])?;
        s.db.execute("INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('test','draft','digest',1,'scheduled')",[])?;
        assert!(check().is_err());
        s.db.execute("DELETE FROM outbox", [])?;
        fs::write(
            &paths.config_file,
            format!("{}\n# edited", fs::read_to_string(&paths.config_file)?),
        )?;
        assert!(convert(&paths, &proof).is_err());
        s.set_state("test", INVENTORY, None)?;
        assert!(check().is_err());
        Ok(())
    }
}
