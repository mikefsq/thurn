use super::*;

/// Return false across filesystems so the caller can switch to resumable copy.
fn rename_tree(from: &Path, to: &Path) -> Result<bool> {
    if let Some(parent) = to.parent() {
        permissions::private_dir().recursive(true).create(parent)?;
    }
    if to.is_dir() {
        std::fs::remove_dir(to)?;
    }
    match filesystem::rename_new(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Copies a folder tree, checking the length of every file.
pub(super) fn copy_tree(from: &Path, to: &Path) -> Result<u64> {
    permissions::private_dir().recursive(true).create(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        #[cfg(windows)]
        permissions::check_path(&src)?;
        if e.file_type()?.is_dir() {
            n += copy_tree(&src, &dst)?;
        } else {
            let len = {
                let mut source = permissions::open_regular(&src)?;
                let mut target = permissions::private_file().create(true).truncate(true).open(&dst)?;
                let count = std::io::copy(&mut source, &mut target)?;
                #[cfg(windows)]
                target.sync_all()?;
                count
            };
            anyhow::ensure!(len == e.metadata()?.len(), "{}: copied short", src.display());
            n += len;
        }
    }
    Ok(n)
}

/// Remove source files only after verifying matching destination bytes. Reconcile new deliveries
/// before removing the original tree.
fn retire_tree(from: &Path, to: &Path) -> Result<usize> {
    let mut left = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        #[cfg(windows)]
        {
            permissions::check_path(&src)?;
            permissions::check_path(&dst)?;
        }
        if e.file_type()?.is_dir() {
            let here = retire_tree(&src, &dst)?;
            left += here;
            if here == 0 {
                match std::fs::remove_dir(&src) {
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => left += 1,
                    r => r?,
                }
            }
        } else if same_file(&src, &dst)? || carry_over(&src, &dst)? {
            std::fs::remove_file(&src)?;
        } else {
            log::warn!(source_path:% = src.display(), destination_path:% = dst.display();
                "Mail file differs from the destination or already exists under another name. Left in place.");
            left += 1;
        }
    }
    Ok(left)
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    match std::fs::metadata(b) {
        Ok(m) if m.is_file() && m.len() == std::fs::metadata(a)?.len() => Ok(std::fs::read(a)? == std::fs::read(b)?),
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Carry over completed deliveries made after copying began. Skip temporary and already copied
/// files.
fn carry_over(src: &Path, dst: &Path) -> Result<bool> {
    let (Some(name), Some(sub), Some(dir)) = (
        src.file_name().and_then(|n| n.to_str()),
        src.parent().and_then(Path::file_name).and_then(|n| n.to_str()),
        dst.parent(),
    ) else {
        return Ok(false);
    };
    let Some(folder) = dir.parent() else { return Ok(false) };
    if !matches!(sub, "cur" | "new") || name.starts_with('.') || dst.try_exists()? {
        return Ok(false);
    }
    let base = Entry::parse("cur", name).base;
    if maildir::list(folder)?.iter().any(|e| e.base == base) {
        return Ok(false);
    }
    permissions::private_dir().recursive(true).create(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut source = permissions::open_regular(src)?;
    let len = std::io::copy(&mut source, &mut tmp)?;
    anyhow::ensure!(len == source.metadata()?.len(), "{}: copied short", src.display());
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dst)?;
    filesystem::sync_dir(dir)?;
    log::info!(source_path:% = src.display(), destination_path:% = dst.display();
        "Mail file arrived after the copy and was carried over");
    Ok(true)
}

/// Nothing is there (no such folder, or an empty one).
pub(super) fn absent_or_empty(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut d) => Ok(d.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) if dir.exists() && !dir.is_dir() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Write the move ID last so the destination can prove its staged copy was complete.
pub(super) const MOVE_MARKER: &str = ".thurn-move";

pub(super) fn move_marker(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(MOVE_MARKER)).ok().map(|s| s.trim().to_string())
}

/// A move of an account's mail to another drive, remembered from before the
/// first file is copied until the original is gone (the `mail_move` entry in `account_state`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MailMove {
    /// Names this move: its staging folder and its completion marker carry it.
    pub(super) id: String,
    /// The account's mail folder, where it was and where it goes.
    pub(super) from: PathBuf,
    pub(super) to: PathBuf,
    /// The new `mail_root` (what `to` is inside).
    pub(super) root: PathBuf,
    /// Once placement is recorded, recovery can finish deleting verified source copies.
    pub(super) placed: bool,
}

impl MailMove {
    pub(super) fn text(&self) -> String {
        serde_json::json!({
            "id": self.id,
            "from": self.from.to_string_lossy(),
            "to": self.to.to_string_lossy(),
            "root": self.root.to_string_lossy(),
            "phase": if self.placed { "placed" } else { "copying" },
        })
        .to_string()
    }

    pub(super) fn parse(text: &str) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_str(text).context("the record of a mail move can't be read")?;
        let field = |k: &str| v[k].as_str().map(str::to_string).with_context(|| format!("the record of a mail move has no {k}"));
        Ok(Self {
            id: field("id")?,
            from: field("from")?.into(),
            to: field("to")?.into(),
            root: field("root")?.into(),
            placed: field("phase")? == "placed",
        })
    }

    /// Stage beside the destination so the final rename stays on one filesystem.
    pub(super) fn staging(&self) -> PathBuf {
        let name = self.to.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.to.with_file_name(format!("{name}.thurn-moving-{}", self.id))
    }
}

impl Store {
    /// Relocate the Maildir before opening it when the account's configured root changes. Use a
    /// rename on the same filesystem and resumable copying across filesystems.
    pub(super) fn move_mail(&self, paths: &Paths) -> Result<()> {
        // Resume an interrupted cross-device move before starting another one.
        // More than one background job can open the store after a settings
        // change. Serialize relocation and snapshot paths under the same lock.
        let _guard = rename::location_lock(paths, true)?;
        // Another process may have marked an account while we waited for this lock.
        verify::ensure_published(&self.db)?;
        let pending = self.mail_moves()?;
        let (accounts, archives) = if paths.config_file.try_exists()? {
            paths.mail_locations()?
        } else {
            Default::default()
        };
        self.roots.replace(accounts.iter().filter_map(|(key, path)| {
            let parent = path.parent()?;
            (parent != self.mail).then(|| (key.clone(), parent.to_owned()))
        }).collect());
        for (account, m) in pending {
            local::protect_archives(&m.from, &archives)?;
            local::protect_archives(&m.to, &archives)?;
            self.finish_mail_move(&account, m)?;
        }
        for (account, location) in accounts {
            let now = self.root(&account).to_path_buf();
            let own = location.file_name().context("Missing Maildir name")?;
            let was = self.state(&account, "mail_root")?.map(PathBuf::from).unwrap_or_else(|| {
                // On an index rebuild a custom directory already lives under its configured parent.
                if own != maildir::account_dir(&account).as_os_str() && location.is_dir() { now.clone() } else { self.mail.clone() }
            });
            self.check_maildir_name(&account, &was, own, &archives)?;
            let (from, to) = (was.join(own), now.join(own));
            local::protect_archives(&to, &archives)?;
            if was == now {
                #[cfg(unix)]
                privacy::protect_account(&to)?;
                if now != self.mail && self.state(&account, "mail_root")?.is_none() {
                    self.set_state(&account, "mail_root", Some(&now.to_string_lossy()))?;
                }
                continue;
            }
            if from.is_dir() {
                local::protect_archives(&from, &archives)?;
                #[cfg(unix)]
                privacy::protect_account(&from)?;
                if !absent_or_empty(&to)? {
                    anyhow::bail!("{account}: can't move its mail to {}: there's already a folder with mail there", to.display());
                }
                log::info!(account = account.as_str(), source_path:% = from.display(), destination_path:% = to.display();
                    "Moving account mail");
                eprintln!("thurn: moving {}'s mail to {} …", crate::terminal_text(&account, false), crate::terminal_text(&now.to_string_lossy(), false));
                if !rename_tree(&from, &to).with_context(|| format!("{account}: moving its mail to {}", now.display()))? {
                    // Record the cross-device copy before writing so recovery can finish updating
                    // mail_root.
                    let m = MailMove { id: crate::compose::random_hex(8)?, from, to, root: now.clone(), placed: false };
                    self.set_mail_move(&account, Some(&m))?;
                    self.finish_mail_move(&account, m)?;
                    continue;
                }
            }
            self.set_state(&account, "mail_root", Some(&now.to_string_lossy()))?;
        }
        Ok(())
    }

    /// Cross-filesystem moves awaiting recovery, grouped by account.
    pub(super) fn mail_moves(&self) -> Result<Vec<(String, MailMove)>> {
        let rows: Vec<(String, String)> = self
            .db
            .prepare("SELECT account, value FROM account_state WHERE key = 'mail_move' ORDER BY account")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(|(account, text)| Ok((account, MailMove::parse(&text)?))).collect()
    }

    pub(super) fn set_mail_move(&self, account: &str, m: Option<&MailMove>) -> Result<()> {
        self.set_state(account, "mail_move", m.map(MailMove::text).as_deref())
    }

    /// Resume from the recorded phase. Only a durable destination marker for this move authorizes
    /// switching mail_root and cleaning up the original. Preserve unrelated destination contents.
    pub(super) fn finish_mail_move(&self, account: &str, m: MailMove) -> Result<()> {
        let complete = |m: &MailMove| move_marker(&m.to).as_deref() == Some(m.id.as_str());
        if !m.placed {
            if !complete(&m) {
                // The source is intact, so an incomplete destination can be copied again.
                if move_marker(&m.to).is_some() || !absent_or_empty(&m.to)? {
                    anyhow::bail!(
                        "{account}: its mail was being moved from {} to {}, but there is other mail at the destination. \
                         Both are left as they are: move one of them away, then start thurn again",
                        m.from.display(),
                        m.to.display()
                    );
                }
                anyhow::ensure!(
                    m.from.is_dir(),
                    "{account}: its mail was being moved from {} to {}, but the first isn't there (a drive that isn't mounted?). Nothing was changed",
                    m.from.display(),
                    m.to.display()
                );
                self.copy_into_place(&m, maildir::flush).with_context(|| format!("{account}: moving its mail to {}", m.root.display()))?;
                anyhow::ensure!(complete(&m), "{account}: the copy at {} isn't marked complete", m.to.display());
            }
            // Promote the completed destination copy to the active mail folder.
            let placed = MailMove { placed: true, ..m.clone() };
            self.transaction(|s| {
                s.set_state(account, "mail_root", Some(&m.root.to_string_lossy()))?;
                s.set_mail_move(account, Some(&placed))
            })?;
        }
        if m.from.exists() {
            anyhow::ensure!(
                complete(&m),
                "{account}: its mail was moved to {}, but that folder no longer says the move finished, and the original is still at {}. \
                 Nothing was removed. If your mail is all in the first, delete the second, then start thurn again",
                m.to.display(),
                m.from.display()
            );
            // Remove only confirmed copies. Another client may have delivered new mail during the
            // move.
            let mut left = retire_tree(&m.from, &m.to).with_context(|| format!("{account}: removing its old mail folder {}", m.from.display()))?;
            if left == 0 {
                match std::fs::remove_dir(&m.from) {
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => left = 1,
                    r => r.with_context(|| format!("{account}: removing its old mail folder {}", m.from.display()))?,
                }
            }
            if left > 0 {
                log::warn!(
                    account, source_path:% = m.from.display(), destination_path:% = m.to.display();
                    "Mail moved. {left} file(s) differed from the copy and were left in the old folder for review."
                );
                eprintln!("thurn: {left} file(s) left in {}; see the log", crate::terminal_text(&m.from.to_string_lossy(), false));
            }
        }
        // Remove recovery metadata once the source is gone.
        if complete(&m) {
            match std::fs::remove_file(m.to.join(MOVE_MARKER)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        self.set_mail_move(account, None)
    }

    /// Mark the staged copy complete before renaming it into an absent or empty destination.
    pub(super) fn copy_into_place(&self, m: &MailMove, flush: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<()> {
        use std::io::Write;
        let stage = m.staging();
        if stage.exists() {
            std::fs::remove_dir_all(&stage)?;
        }
        if let Some(parent) = m.to.parent() {
            permissions::private_dir().recursive(true).create(parent)?;
        }
        copy_tree(&m.from, &stage)?;
        flush(&stage)?;
        // Mark the copy complete only after flushing it to disk.
        let mut marker = permissions::private_file().create(true).truncate(true).open(stage.join(MOVE_MARKER))?;
        marker.write_all(m.id.as_bytes())?;
        marker.sync_all()?;
        drop(marker);
        filesystem::sync_dir(&stage)?;
        if m.to.is_dir() {
            std::fs::remove_dir(&m.to)?;
        }
        filesystem::rename_new(&stage, &m.to)?;
        if let Some(parent) = m.to.parent() {
            filesystem::sync_dir(parent)?;
        }
        Ok(())
    }
}

impl Store {
    /// Relocate the local file after a server move so the next listing can adopt it.
    pub fn relocate(&self, id: i64, to: i64) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| s.relocate_locked(id, to))
    }

    fn relocate_locked(&self, id: i64, to: i64) -> Result<()> {
        let (from, uid, file, sha, msgid, date, flags): (i64, u32, Option<String>, Option<String>, Option<String>, i64, u8) =
            self.db.query_row(
                "SELECT folder_id, uid, file, coalesce(sha256, partial_sha256), message_id, date, flags FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )?;
        if let (Some(file), Some(sha)) = (file, sha) {
            let e = Entry::from_rel(&file);
            // The destination folder assigns its own UID.
            let base = match e.base.find(",U=") {
                Some(i) => e.base[..i].to_string(),
                None => e.base.clone(),
            };
            let mut dest = Entry { base: format!("{base}.moved"), ..e.clone() };
            let to_dir = self.dir(to)?;
            while to_dir.join(dest.rel()).exists() {
                dest.base.push('x');
            }
            self.db.execute(
                "INSERT OR IGNORE INTO pending (folder_id, file, sha256, message_id, date, flags, uploaded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
                params![to, dest.rel(), sha, msgid, date, flags],
            )?;
            filesystem::rename_new(&self.dir(from)?.join(e.rel()), &to_dir.join(dest.rel()))?;
        }
        self.db.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        self.drop_rid(from, uid)?;
        self.flush()
    }

    /// Another connection may already have reconciled the server move during the request.
    pub(crate) fn retire_archive_source(&self, id: i64, folder: i64, uid: u32, trash: Option<i64>) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| {
            if s.folder_of(id)? != Some(folder) || !s.location(id)?.is_some_and(|l| l.uid == uid) {
                return Ok(());
            }
            match trash {
                Some(dest) => s.relocate_locked(id, dest),
                None => s.discard_locked(id),
            }
        })
    }

    /// Remove the local copy after permanent deletion on the server.
    pub fn discard(&self, id: i64) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| s.discard_locked(id))
    }

    fn discard_locked(&self, id: i64) -> Result<()> {
        let (folder, uid, file): (i64, u32, Option<String>) = self.db.query_row(
            "SELECT folder_id, uid, file FROM messages WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if let Some(f) = file {
            let dir = self.dir(folder)?;
            match std::fs::remove_file(dir.join(f)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            maildir::flush(&dir)?;
        }
        self.db.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        self.drop_rid(folder, uid)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
