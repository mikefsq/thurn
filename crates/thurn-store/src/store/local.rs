//! Index existing Maildirs in place. A filename's unique part is its identity within a folder.
use super::{Store, parse_header, sha_hex};
use crate::platform::filesystem::rename_new;
use crate::{
    Paths,
    model::mail::{FolderOp, Target},
    config::{Config, LocalMailbox, edit::{ConfigEdit, validate_text}},
    maildir::{self, Entry},
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

pub fn archive_basename(digest: &str) -> String { format!("thurn-archive-{digest}") }

pub fn archive_pending_key(folder: i64, digest: &str) -> String {
    format!("archive_pending.{folder}.{digest}")
}

pub fn check_dir(dir: &Path) -> Result<()> {
    for sub in ["cur", "new", "tmp"] {
        #[cfg(windows)]
        crate::platform::permissions::check_path(&dir.join(sub))?;
        ensure!(
            fs::symlink_metadata(dir.join(sub)).is_ok_and(|m| m.is_dir()),
            "Choose a Maildir containing cur, new and tmp directories"
        );
    }
    Ok(())
}

pub fn validate_root(paths: &Paths, dir: &Path) -> Result<()> {
    check_root(dir)?;
    validate_location(paths, dir)
}

// Resolve existing ancestors too: the last folder may not exist until the first sync.
fn resolved_location(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err() => {
            let parent = path.parent().context("Missing mail directory")?;
            let leaf = path.file_name().context("Invalid mail directory")?;
            Ok(resolved_location(parent)?.join(leaf))
        }
        Err(e) => Err(e).with_context(|| format!("Resolve mail directory {}", path.display())),
    }
}

pub fn overlaps(a: &Path, b: &Path) -> Result<bool> {
    let nested = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    Ok(nested(a, b) || nested(&resolved_location(&std::path::absolute(a)?)?, &resolved_location(&std::path::absolute(b)?)?))
}

// Retain ownership even when an older configuration omits the local account.
pub const ARCHIVE_MARKER: &str = ".thurn-local-archive";

pub(crate) fn protect_archives(dir: &Path, archives: &[LocalMailbox]) -> Result<()> {
    ensure!(!dir.join(ARCHIVE_MARKER).try_exists()?,
        "{} is a converted local archive. Add a new mail account to sync again.", dir.display());
    for archive in archives {
        ensure!(!overlaps(dir, &archive.path)?, "{} overlaps the local Maildir for {:?}", dir.display(), archive.name);
    }
    Ok(())
}

pub fn validate_location(paths: &Paths, dir: &Path) -> Result<()> {
    if !paths.config_file.try_exists()? {
        return Ok(());
    }
    for managed in paths.mail_locations()?.0.into_values() {
        ensure!(
            !overlaps(dir, &managed)?,
            "This directory overlaps a synced account's mail"
        );
    }
    Ok(())
}

// Synced accounts have a peer INBOX alongside Sent etc. Traditional
// Maildirs put the inbox directly at the root. Never silently switch a
// damaged root to the other layout.
fn check_root(root: &Path) -> Result<bool> {
    if ["cur", "new", "tmp"].iter().any(|s| root.join(s).exists()) {
        check_dir(root)?;
        Ok(false)
    } else {
        let inbox = root.join("INBOX");
        ensure!(fs::symlink_metadata(&inbox).is_ok_and(|m| m.is_dir()), "Missing Maildir inbox");
        check_dir(&inbox)?;
        Ok(true)
    }
}

pub(super) fn folders(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let split = check_root(root)?;
    ensure!(root.canonicalize()? == root, "Maildir location changed");
    let mut found = BTreeMap::new();
    if !split { found.insert("INBOX".to_string(), root.to_owned()); }
    let mut pending = vec![(String::new(), root.to_owned())];
    while let Some((parent, path)) = pending.pop() {
        for child in fs::read_dir(path)? {
            let child = child?;
            if !child.file_type()?.is_dir() {
                continue;
            }
            #[cfg(windows)]
            crate::platform::permissions::check_path(&child.path())?;
            let name = child.file_name();
            let Some(name) = name.to_str() else { continue };
            if matches!(name, "cur" | "new" | "tmp") { continue; }
            let selectable = maildir::intact(&child.path());
            // A server can list nested mailboxes with a non-selectable parent.
            if !selectable && (!split || name.starts_with('.')) { continue; }
            let part = name
                .strip_prefix('.')
                .map(|n| n.replace('.', "/"))
                .unwrap_or_else(|| name.to_owned());
            let display = if parent.is_empty() {
                part
            } else {
                format!("{parent}/{part}")
            };
            if selectable {
                check_dir(&child.path())?;
                ensure!(found.insert(display.clone(), child.path()).is_none(),
                    "Multiple local folders map to {display}");
            } else {
                ensure!(!["cur","new","tmp"].iter().any(|d| child.path().join(d).exists()),
                    "Incomplete Maildir for {display}");
            }
            pending.push((display, child.path()));
        }
    }
    Ok(found)
}

fn role(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "inbox" => Some("inbox"),
        "trash" => Some("trash"),
        "archive" => Some("archive"),
        "junk" | "spam" => Some("junk"),
        "drafts" => Some("drafts"),
        "sent" => Some("sent"),
        _ => None,
    }
}

impl Store {
    // Persist this before publishing a file so a crash cannot leave the folder
    // marked clean when the directory timestamp happens to stay the same.
    pub fn invalidate_archive(&self, folder: i64) -> Result<()> {
        self.db.execute("UPDATE folders SET scan_mtime=0 WHERE id=?1", [folder])?;
        Ok(())
    }

    pub fn archive_matches(&self, folder: i64, digest: &str) -> Result<Vec<String>> {
        let mut query = self.db.prepare("SELECT file FROM messages WHERE sha256=?1 AND folder_id=?2 AND body_state=1 AND file IS NOT NULL")?;
        Ok(query.query_map(params![digest, folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn check_local_source(&self, local: &LocalMailbox) -> Result<()> {
        // Synced folders store relative paths. Local archives can have a
        // Unix root, a Windows drive prefix or an absolute UNC prefix.
        let mut query = self.db.prepare_cached("SELECT dir FROM folders WHERE account=?1")?;
        let mut rows = query.query([&local.name])?;
        while let Some(row) = rows.next()? {
            ensure!(super::is_local_dir(&row.get::<_, String>(0)?),
                "This account name already belongs to a different mailbox");
        }
        ensure!(
            self
                    .state(&local.name, "local.path")?
                    .is_none_or(|p| Path::new(&p) == local.path),
            "This account name already belongs to a different mailbox"
        );
        Ok(())
    }

    fn local_folder(&self, account: &str, name: &str, path: &Path) -> Result<(i64, bool)> {
        let path = path.to_str().context("Maildir path must be UTF-8")?;
        if let Some(id) = self.folder_named(account, name)? {
            let moved = self.dir(id)? != Path::new(path);
            if moved {
                self.db.execute(
                    "UPDATE folders SET dir=?2,scan_mtime=0 WHERE id=?1",
                    params![id, path],
                )?;
            }
            return Ok((id, moved));
        }
        let id = self.db.query_row(
            "INSERT INTO folders(account,name,dir,delim,special) VALUES(?1,?2,?3,'/',?4)
            RETURNING id",
            params![account, name, path, role(name)],
            |r| r.get(0),
        )?;
        Ok((id, true))
    }

    pub fn scan_local(&self, local: &LocalMailbox) -> Result<bool> {
        self.check_local_source(local)?;
        let dirs = folders(&local.path)?;
        if self.state(&local.name, "local.path")?.is_none() {
            self.set_state(&local.name, "local.path", local.path.to_str())?;
        }
        let mut changed = false;
        let cache_before = maildir::mtime_cache_cutoff();
        for (name, path) in &dirs {
            let (fid, folder_changed) = self.local_folder(&local.name, name, path)?;
            changed |= folder_changed;
            let stamp = maildir::mtime(path);
            let cache_stamp = if stamp < cache_before { stamp } else { 0 };
            let previous: i64 =
                self.db
                    .query_row("SELECT scan_mtime FROM folders WHERE id=?1", [fid], |r| {
                        r.get(0)
                    })?;
            if cache_stamp != 0 && cache_stamp == previous {
                continue;
            }
            // Match exact paths first. Another writer can leave two distinct messages
            // with the same basename in cur/ and new/ (or with different flags).
            let mut files = HashMap::new();
            for sub in ["cur", "new"] {
                for file in fs::read_dir(path.join(sub))? {
                    let file = file?;
                    if !file.file_type()?.is_file() { continue; }
                    let filename = file.file_name();
                    let Some(filename) = filename.to_str().filter(|n| !n.starts_with('.')) else { continue };
                    files.insert(format!("{sub}/{filename}"), Entry::parse(sub, filename));
                }
            }
            let mut missing: HashMap<(String, String), Vec<i64>> = HashMap::new();
            let mut stmt = self.db.prepare("SELECT id,file,sha256 FROM messages WHERE folder_id=?1")?;
            for row in stmt.query_map([fid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
                let (id, rel, digest) = row?;
                if files.remove(&rel).is_none() {
                    let (_, name) = rel.split_once('/').context("Invalid local message filename")?;
                    missing.entry((Entry::parse("cur", name).base, digest)).or_default().push(id);
                }
            }
            if files.is_empty() && missing.is_empty() && cache_stamp == previous {
                continue;
            }
            changed |= !files.is_empty() || !missing.is_empty();
            let mut uid = self.max_uid(fid)?;
            for (rel, entry) in files {
                let file = path.join(&rel);
                let raw = fs::read(&file)?;
                let digest = sha_hex(&raw);
                if let Some(id) = missing.get_mut(&(entry.base.clone(), digest.clone())).and_then(Vec::pop) {
                    self.db.execute("UPDATE messages SET file=?2,flags=?3,synced_flags=?3 WHERE id=?1",
                        params![id, rel, entry.flags()])?;
                    continue;
                }
                let received = file
                    .metadata()?
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|t| t.as_secs() as i64);
                uid = uid.checked_add(1).context("Local folder is full")?;
                let h = parse_header(uid, &raw, received, raw.len().try_into()?, entry.flags());
                self.transaction(|s| {
                    s.db.execute("INSERT INTO messages(folder_id,uid,date,received,sender,sender_addr,recipients,subject,message_id,refs,size,flags,synced_flags,file,sha256,body_state)
                        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13,?14,1)",
                        params![fid,uid,h.date,h.received,h.sender,h.sender_addr,h.recipients,h.subject,h.message_id,h.refs,h.size,h.flags,rel,digest])?;
                    s.index_body(s.db.last_insert_rowid(), &raw)?;
                    // The content index now locates this delivery even after a flag rename.
                    if entry.base == archive_basename(&digest) {
                        s.set_state(&local.name, &archive_pending_key(fid, &digest), None)?;
                    }
                    Ok(())
                })?;
            }
            self.transaction(|s| {
                for id in missing.values().flatten() {
                    s.db.execute("DELETE FROM messages WHERE id=?1", [id])?;
                }
                s.db.execute(
                    "UPDATE folders SET scan_mtime=?2 WHERE id=?1",
                    params![fid, cache_stamp],
                )?;
                Ok(())
            })?;
        }
        for name in self.selectable_folder_names(&local.name)? {
            if !dirs.contains_key(&name) {
                self.db.execute(
                    "DELETE FROM folders WHERE account=?1 AND name=?2",
                    params![local.name, name],
                )?;
                changed = true;
            }
        }
        Ok(changed)
    }

    pub fn local_message(&self, local: &LocalMailbox, id: i64) -> Result<(PathBuf, String, String)> {
        let (path,name,rel):(String,String,String)=self.db.query_row("SELECT f.dir,f.name,m.file FROM messages m JOIN folders f ON m.folder_id=f.id WHERE f.account=?1 AND m.id=?2",params![local.name,id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let path = PathBuf::from(path);
        ensure!(
            path.starts_with(&local.path) && path.canonicalize()? == path,
            "Maildir moved"
        );
        check_dir(&path)?;
        ensure!(
            fs::symlink_metadata(path.join(&rel))?.is_file(),
            "Message file changed"
        );
        Ok((path, name, rel))
    }

    pub fn local_flag(
        &self,
        local: &LocalMailbox,
        id: i64,
        flag: u8,
        on: bool,
    ) -> Result<()> {
        let (dir, _, rel) = self.local_message(local, id)?;
        let (sub, name) = rel.split_once('/').context("Invalid message filename")?;
        let entry = Entry::parse(if sub == "new" { "new" } else { "cur" }, name);
        let flags = if on {
            entry.flags() | flag
        } else {
            entry.flags() & !flag
        };
        let next = entry.with_flags(flags).rel();
        if flags != entry.flags() {
            rename_new(&dir.join(&rel), &dir.join(&next)).with_context(|| format!("Could not change flags on {name}"))?;
        }
        self.db.execute(
            "UPDATE messages SET flags=?2,synced_flags=?2,file=?3 WHERE id=?1",
            params![id, flags, if flags == entry.flags() { rel } else { next }],
        )?;
        Ok(())
    }

    pub fn local_move(&self, local: &LocalMailbox, id: i64, target: &Target) -> Result<String> {
        let (dir, name, rel) = self.local_message(local, id)?;
        if target == &Target::Delete || (target == &Target::Trash && role(&name) == Some("trash")) {
            fs::remove_file(dir.join(rel))?;
            self.db.execute("DELETE FROM messages WHERE id=?1", [id])?;
            return Ok("deleted permanently".into());
        }
        let dest = match target {
            Target::Folder(n) => n.clone(),
            Target::Trash => "Trash".into(),
            Target::Archive => "Archive".into(),
            Target::Junk => "Junk".into(),
            Target::Delete => unreachable!(),
        };
        let dirs = folders(&local.path)?;
        let existing = dirs.get(&dest).or_else(|| {
            if matches!(target, Target::Folder(_)) {
                None
            } else {
                dirs.iter()
                    .find(|(n, _)| role(n) == role(&dest))
                    .map(|(_, p)| p)
            }
        });
        let destdir = match existing {
            Some(p) => p.clone(),
            None if matches!(target, Target::Folder(_)) => anyhow::bail!("No local folder {dest}"),
            None => {
                let path = local.path.join(format!(".{dest}"));
                fs::create_dir(&path)?;
                maildir::create(&path)?;
                path
            }
        };
        if dir == destdir {
            return Ok(format!("already in {name}"));
        }
        let destname = dirs
            .iter()
            .find(|(_, p)| **p == destdir)
            .map(|(n, _)| n)
            .unwrap_or(&dest);
        let (fid, _) = self.local_folder(&local.name, destname, &destdir)?;
        let uid = self
            .max_uid(fid)?
            .checked_add(1)
            .context("Local folder is full")?;
        // A fresh unique part also avoids collisions with a differently flagged copy in cur/.
        let (_, filename) = rel.split_once('/').context("Invalid message filename")?;
        let sub = if rel.starts_with("new/") {
            "new"
        } else {
            "cur"
        };
        let mut entry = Entry::parse(sub, filename);
        entry.base = format!("{}.thurn", crate::ids::random_hex(16)?);
        let next = entry.rel();
        rename_new(&dir.join(rel), &destdir.join(&next))?;
        self.db.execute(
            "UPDATE messages SET folder_id=?2,uid=?3,file=?4 WHERE id=?1",
            params![id, fid, uid, next],
        )?;
        Ok(target.moved_to(destname))
    }
}

impl Store {
    pub fn local_folder_action(
        &self,
        local: &LocalMailbox,
        op: &FolderOp,
    ) -> Result<()> {
        use FolderOp;
        use std::path::Component;
        let dirs = folders(&local.path)?;
        let get = |name: &str| dirs.get(name).context("Local folder is missing");
        let leaf = |name: &str| -> Result<()> {
            #[cfg(windows)]
            maildir::validate_name(name)?;
            ensure!(
                matches!(
                    Path::new(name).components().collect::<Vec<_>>().as_slice(),
                    [Component::Normal(_)]
                ) && !name.contains(['/', '.'])
                    && !name.trim().is_empty()
                    && !matches!(name, "cur" | "tmp" | "new"),
                "Choose a single folder name without dots or slashes"
            );
            Ok(())
        };
        match op {
            FolderOp::Create { parent, name } => {
                leaf(name)?;
                let parent = parent.as_deref().filter(|p| *p != "INBOX");
                if let Some(p) = parent {
                    get(p)?;
                }
                let full = parent
                    .map(|p| format!("{p}/{name}"))
                    .unwrap_or_else(|| name.clone());
                ensure!(!dirs.contains_key(&full), "Folder already exists");
                let path = local.path.join(format!(".{}", full.replace('/', ".")));
                fs::create_dir(&path)?;
                maildir::create(&path)?;
            }
            FolderOp::Empty { folder } => {
                ensure!(
                    matches!(role(folder), Some("trash" | "junk")),
                    "Only Trash and Junk can be emptied"
                );
                let fid = self
                    .folder_named(&local.name, folder)?
                    .context("Folder missing")?;
                for (id, _) in self.uids_in(fid)? {
                    self.local_move(local, id, &Target::Delete)?;
                }
            }
            FolderOp::Delete { folder } | FolderOp::Rename { folder, .. } => {
                ensure!(
                    folder != "INBOX",
                    "The Maildir root cannot be removed or renamed"
                );
                let path = get(folder)?;
                ensure!(
                    !dirs.keys().any(|n| n.starts_with(&format!("{folder}/"))),
                    "Move or rename child folders first"
                );
                if let FolderOp::Rename { name, .. } = op {
                    leaf(name)?;
                    let full = folder
                        .rsplit_once('/')
                        .map(|(p, _)| format!("{p}/{name}"))
                        .unwrap_or_else(|| name.clone());
                    ensure!(!dirs.contains_key(&full), "Folder already exists");
                    let target = if path.file_name().unwrap().to_string_lossy().starts_with('.') {
                        local.path.join(format!(".{}", full.replace('/', ".")))
                    } else {
                        path.with_file_name(name)
                    };
                    rename_new(path, &target)?;
                    self.db.execute(
                        "UPDATE folders SET dir=?1,name=?2,special=?3 WHERE account=?4 AND name=?5",
                        params![target.to_str(), full, role(&full), local.name, folder],
                    )?;
                } else {
                    for entry in fs::read_dir(path)? {
                        let e = entry?;
                        ensure!(
                            ["cur", "new", "tmp"].iter().any(|n| e.file_name() == *n)
                                && fs::read_dir(e.path())?.next().is_none(),
                            "Only empty local folders can be removed"
                        );
                    }
                    for sub in ["cur", "new", "tmp"] {
                        fs::remove_dir(path.join(sub))?;
                    }
                    fs::remove_dir(path)?;
                }
            }
        }
        Ok(())
    }
}

pub fn add_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    let path = directory.canonicalize().context("Open the Maildir folder")?;
    validate_root(paths, &path)?;
    register_local(paths, name, &path, false)
}

/// Initialize a new or empty directory as a private Maildir and attach it.
pub fn create_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    anyhow::ensure!(directory.is_absolute(), "Choose a folder or enter its full path");
    let path = if directory.try_exists()? {
        directory.canonicalize()?
    } else {
        let parent = directory.parent().context("Choose a folder for the archive")?;
        parent.canonicalize().context("Choose an existing parent folder")?
            .join(directory.file_name().context("Enter a name for the archive folder")?)
    };
    validate_location(paths, &path)?;
    register_local(paths, name, &path, true)
}

fn register_local(paths: &Paths, name: &str, path: &Path, create: bool) -> Result<Config> {
    let store = Store::open(paths)?;
    let (file, mut doc) = ConfigEdit::open(&paths.config_file)?;
    let mut table = toml_edit::Table::new();
    table["id"] = toml_edit::value(uuid::Uuid::new_v4().to_string());
    table["display_name"] = toml_edit::value(name.trim());
    table["path"] = toml_edit::value(path.to_str().context("Maildir path must be UTF-8")?);
    doc.entry("local").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut().context("expected [[local]]")?.push(table);
    let cfg = validate_text(&doc.to_string())?;
    store.check_local_source(cfg.local.last().unwrap())?;
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        if create {
            let dir = crate::platform::permissions::private_dir();
            if path.try_exists()? {
                anyhow::ensure!(path.is_dir() && path.read_dir()?.next().is_none(), "Choose an empty folder or enter a new folder path");
            } else {
                dir.create(path).context("Create the archive folder")?;
                created.push(path.to_owned());
            }
            for sub in ["cur", "new", "tmp"] {
                let child = path.join(sub);
                dir.create(&child).with_context(|| format!("Create Maildir directory {sub}"))?;
                created.push(child);
            }
        }
        file.write(&doc.to_string())
    })();
    if let Err(error) = result {
        for dir in created.iter().rev() {
            // A delivery made during setup belongs to the user.
            let _ = std::fs::remove_dir(dir);
        }
        return Err(error);
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preserves_an_existing_delivery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        std::fs::write(&from, "original")?;
        std::fs::write(&to, "delivery")?;
        let err = rename_new(&from, &to).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(from)?, "original");
        assert_eq!(std::fs::read_to_string(to)?, "delivery");
        Ok(())
    }

}
