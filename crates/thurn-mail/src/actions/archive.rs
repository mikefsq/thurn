//! Copy complete MIME into a configured Maildir before retiring a move's source.
use super::{Remote, Target};
use crate::platform::{filesystem, permissions};
use crate::{
    Paths,
    config::{Config, LocalMailbox},
    maildir::Entry,
    store::{self, Folder, Location, Row, Store},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub struct ArchiveTransfer<'a> {
    pub paths: &'a Paths,
    pub store: &'a Store,
    pub destination: &'a Folder,
    pub archive: &'a LocalMailbox,
    pub moving: bool,
}

impl ArchiveTransfer<'_> {
    pub async fn transfer(&self, row: &Row) -> Result<()> {
        ensure!(row.folder_id != self.destination.id, "Message is already in the destination folder");
        let s = self.store;
        let cfg = Config::existing(&self.paths.config_file)?;
        let loc = s.location(row.id)?.context("Source message disappeared")?;
        self.check_source(row, &loc)?;
        let source = cfg.local.iter().find(|a| a.name == loc.account);
        // Opposing moves between archives must take the two locks in the same order.
        let mut locals = vec![self.archive];
        if let Some(other) = source.filter(|l| *l != self.archive) {
            locals.push(other);
            locals.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let mut locks = Vec::new();
        for local in locals {
            locks.push(self.lock(local).await?);
        }
        let current = Config::existing(&self.paths.config_file)?;
        ensure!(
            current.local.contains(self.archive)
                && source.is_none_or(|l| current.local.contains(l)),
            "Maildir account changed"
        );
        let cached = s.transaction(|s| {
            self.check_source(row, &loc)?;
            s.load_complete_body(row.id)
        })?;

        if let Some(local) = source {
            let raw = cached.context("Local message file is unavailable")?;
            self.deliver(row, &raw)?;
            if self.moving {
                self.check_source(row, &loc)?;
                let (dir, _, rel) = s.local_message(local, row.id)?;
                verify_bytes(&fs::File::open(dir.join(rel))?, &raw)
                    .context("Message saved in the archive, but the local original changed")?;
                s.local_move(local, row.id, &Target::Delete)
                    .context("Archived, but removing the local original failed")?;
                self.finish(row)?;
            }
        } else {
            let acct = current.account(&loc.account)?;
            if !self.moving
                && let Some(raw) = cached.as_ref()
            {
                return self.deliver(row, raw);
            }
            if acct.receives_graph() {
                self.transfer_from_remote(
                    &mut crate::graph_inbox::GraphRemote::connect(acct, self.paths).await?,
                    row,
                    &loc,
                    cached,
                )
                .await?;
            } else if acct.is_jmap() {
                self.transfer_from_remote(
                    &mut crate::jmap::JmapRemote::connect(acct, self.paths).await?,
                    row,
                    &loc,
                    cached,
                )
                .await?;
            } else {
                self.transfer_from_remote(
                    &mut crate::sync::Link::connect(acct, self.paths).await?,
                    row,
                    &loc,
                    cached,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn lock(&self, local: &LocalMailbox) -> Result<store::AccountLock> {
        for _ in 0..50 {
            if let Some(lock) = store::lock_account(&self.paths.data_dir, &local.name)? {
                return Ok(lock);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        anyhow::bail!("{} is busy. Try again when indexing finishes.", local.name)
    }

    fn check_source(&self, row: &Row, loc: &Location) -> Result<()> {
        ensure!(
            self.store.folder_of(row.id)? == Some(row.folder_id)
                && self
                    .store
                    .location(row.id)?
                    .is_some_and(|l| l.account == loc.account
                        && l.folder == loc.folder
                        && l.uid == loc.uid),
            "Source message moved. Refresh the folder and try again."
        );
        Ok(())
    }

    async fn transfer_from_remote<R: Remote>(
        &self,
        remote: &mut R,
        row: &Row,
        loc: &Location,
        cached: Option<Vec<u8>>,
    ) -> Result<()> {
        let target = self.store.capture(row.id, R::KIND)?.context("Message is gone")?;
        let epoch = self.store.folder_state(row.folder_id)?.uidvalidity;
        ensure!(
            loc.uid != 0 && remote.matches_uidvalidity(&loc.folder, epoch).await?,
            "Source folder changed. Sync it before archiving."
        );
        self.check_source(row, loc)?;
        let raw = match cached {
            Some(raw) => raw,
            None => {
                remote
                    .fetch_message(&target)
                    .await?
            }
        };
        self.check_source(row, loc)?;
        ensure!(self.store.still_current(&target)?, "Source changed while downloading");
        self.deliver(row, &raw)?;
        if self.moving {
            self.check_source(row, loc)?;
            let trash = self
                .store
                .special_folder(&loc.account, "trash")?
                .filter(|(fid, _)| *fid != row.folder_id);
            match &trash {
                Some((_, name)) => remote.move_msg(&target, name, true).await,
                None => remote.delete_msg(&target).await,
            }
                .context("Message saved in the archive, but the server did not confirm removal from the source folder")?;
            self.store
                .retire_archive_source(row.id, row.folder_id, loc.uid, trash.map(|(fid, _)| fid))
                .context(
                    "Server confirmed the move. Refresh the source folder to update its cache",
                )?;
            self.finish(row)?;
        }
        Ok(())
    }

    // Earlier builds recorded only in-flight moves, using the source row as the key.
    fn receipt(&self, row: &Row) -> String {
        format!(
            "archive_move.{}.{}.{}",
            self.destination.id, row.folder_id, row.id
        )
    }

    fn finish(&self, row: &Row) -> Result<()> {
        self.store
            .set_state(&self.archive.name, &self.receipt(row), None)
    }

    fn destination_dir(&self) -> Result<PathBuf> {
        ensure!(
            self.destination.account == self.archive.name
                && self
                    .store
                    .folder_named(&self.archive.name, &self.destination.name)?
                    == Some(self.destination.id),
            "Archive folder changed"
        );
        let dir = self.store.dir(self.destination.id)?;
        ensure!(
            dir.starts_with(&self.archive.path) && dir.canonicalize()? == dir,
            "Archive folder moved"
        );
        store::local::validate_root(self.paths, &self.archive.path)?;
        store::local::check_dir(&dir)?;
        Ok(dir)
    }

    fn deliver(&self, row: &Row, raw: &[u8]) -> Result<()> {
        ensure!(!raw.is_empty(), "Empty message returned by the source");
        let dir = self.destination_dir()?;
        ensure!(
            !crate::partial::has_placeholder(raw),
            "The message still contains deferred attachments"
        );
        let digest = store::digest(raw);
        let entry = Entry {
            sub: "new",
            suffix: "",
            base: store::local::archive_basename(&digest),
            info: String::new(),
        }
        .with_flags(row.flags & !store::DELETED);
        let expected = entry.rel();
        let fid = self.destination.id;
        let pending_key = store::local::archive_pending_key(fid, &digest);
        let pending = self.store.state(&self.archive.name, &pending_key)?;
        let old_move = self.store.state(&self.archive.name, &self.receipt(row))?;
        let mut candidates = self.store.archive_matches(fid, &digest)?;
        candidates.extend(pending);
        candidates.push(expected.clone());
        let mut file = existing_file(&dir, &candidates)?;
        if file.is_none() && (candidates.len() > 1 || old_move.is_some()) {
            // A client may have changed the whole filename, including its unique part.
            // A stale path is evidence of a change even if both timestamps match.
            self.store.invalidate_archive(fid)?;
            self.store.scan_local(self.archive)?;
            ensure!(self.destination_dir()? == dir, "Archive folder moved");
            let refreshed = self.store.archive_matches(fid, &digest)?;
            file = existing_file(&dir, &refreshed)?;
            ensure!(refreshed.is_empty() || file.is_some(), "Archive changed during indexing. Retry the transfer.");
        }
        let file = match file {
            Some(path) => path,
            None => {
                // Store the retry key and force the next scan in the same transaction.
                self.store.transaction(|s| {
                    s.invalidate_archive(fid)?;
                    s.set_state(&self.archive.name, &pending_key, Some(&expected))
                })?;
                let path = dir.join(expected);
                filesystem::publish_new(&dir.join("tmp"), &path, raw)?;
                path
            }
        };
        ensure!(
            fs::symlink_metadata(&file)?.is_file(),
            "Archive file changed"
        );
        #[cfg(unix)]
        let saved = permissions::open_regular(&file)?;
        #[cfg(windows)]
        let saved = permissions::private_file().read(true).open(&file)?;
        verify_bytes(&saved, raw).context("Archive contents differ from the source")?;
        saved.sync_all()?;
        filesystem::sync_dir(file.parent().context("Missing Maildir")?)?;
        let linked = fs::symlink_metadata(&file)?;
        ensure!(
            linked.is_file() && filesystem::handle_id(&saved)? == filesystem::file_id(&file)?,
            "Archive file moved during verification. Retry the transfer."
        );
        Ok(())
    }
}

fn existing_file(dir: &Path, candidates: &[String]) -> Result<Option<PathBuf>> {
    use std::path::Component::Normal;
    for rel in candidates {
        ensure!(
            matches!(Path::new(rel).components().collect::<Vec<_>>().as_slice(),
                [Normal(sub), Normal(_)] if *sub == "new" || *sub == "cur"),
            "Invalid archive filename"
        );
        let path = dir.join(rel);
        if path.try_exists()? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn verify_bytes(mut file: &fs::File, raw: &[u8]) -> Result<()> {
    ensure!(
        file.metadata()?.len() == raw.len() as u64,
        "Message size changed"
    );
    let mut buffer = [0; 16384];
    for bytes in raw.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..bytes.len()])?;
        ensure!(&buffer[..bytes.len()] == bytes, "Message contents changed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        maildir, store::local as accounts,
        sync::testing::{Server, fixture},
    };

    // Reproduce a filesystem that gives both scans the same directory timestamp.
    fn set_stamp(local: &LocalMailbox, stamp: std::time::SystemTime) -> Result<()> {
        for sub in ["new", "cur"] {
            crate::platform::filesystem::test_directory(&local.path.join(sub))?.set_modified(stamp)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn archive_copy_rechecks_source_after_fetch() -> Result<()> {
        let (temp, ctx, store, inbox, _, _) = fixture();
        let cfg = accounts::create_local(&ctx.paths, "Disk", &temp.path().join("Disk"))?;
        let archive = &cfg.local[0];
        store.scan_local(archive)?;
        let folder = store.folders()?.into_iter().find(|f| f.account == archive.name).unwrap();
        let raw = b"Subject: old\r\n\r\nOriginal message";
        store.insert_headers(inbox, &[store::parse_header(7, raw, None, raw.len() as u32, 0)])?;
        let row = store.list(&[inbox])?.pop().unwrap();
        let loc = store.location(row.id)?.unwrap();
        let transfer = ArchiveTransfer { paths: &ctx.paths, store: &store, destination: &folder, archive, moving: false };
        let mut server = Server::default();
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        server.message = raw.to_vec();
        server.gate = Some(gate.clone());
        let other = Store::open(&ctx.paths)?;
        let replace = async {
            gate.wait().await;
            other.delete_uids(inbox, &[7]).unwrap();
            other.insert_headers(inbox, &[store::parse_header(7, b"Subject: new\r\n\r\n", None, 20, 0)]).unwrap();
            gate.wait().await;
        };
        let (result, ()) = tokio::join!(transfer.transfer_from_remote(&mut server, &row, &loc, None), replace);
        assert!(result.is_err());
        assert!(crate::maildir::list(&transfer.destination_dir()?)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn partial_mail_is_archived_in_full_and_a_failed_move_can_be_retried() -> Result<()> {
        let (temp, ctx, store, inbox, _, _) = fixture();
        let cfg = accounts::create_local(&ctx.paths, "Disk", &temp.path().join("Disk"))?;
        let archive = &cfg.local[0];
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        set_stamp(archive, stamp)?;
        store.scan_local(archive)?;
        let folder = store
            .folders()?
            .into_iter()
            .find(|f| f.account == archive.name)
            .unwrap();
        let raw = b"Subject: Archive test\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=agenda.pdf\r\n\r\n%PDF-1.4\x00\xff";
        let header = store::parse_header(7, raw, None, raw.len() as u32, store::SEEN);
        store.insert_headers(inbox, &[header])?;
        store.store_partial(inbox, 7, b"Subject: Archive test\r\n\r\nplaceholder")?;
        let row = store.list(&[inbox])?.pop().unwrap();
        let loc = store.location(row.id)?.unwrap();
        let transfer = ArchiveTransfer {
            paths: &ctx.paths,
            store: &store,
            destination: &folder,
            archive,
            moving: true,
        };
        let mut server = Server { message: b"Content-Type: message/external-body; access-type=x-thurn\r\n\r\nContent-Type: application/pdf\r\n".to_vec(), ..Default::default() };
        assert!(
            transfer
                .transfer_from_remote(&mut server, &row, &loc, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("deferred attachments")
        );
        assert!(server.moves.is_empty());
        assert!(maildir::list(&archive.path)?.is_empty());
        server.message = raw.to_vec();
        fs::rename(archive.path.join("tmp"), archive.path.join("offline"))?;
        assert!(
            transfer
                .transfer_from_remote(&mut server, &row, &loc, None)
                .await
                .is_err()
        );
        assert!(server.moves.is_empty());
        fs::rename(archive.path.join("offline"), archive.path.join("tmp"))?;
        assert!(
            transfer
                .transfer_from_remote(&mut server, &row, &loc, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("server did not confirm")
        );
        assert_eq!(store.folder_of(row.id)?, Some(inbox));
        let path = archive
            .path
            .join(maildir::list(&archive.path)?.pop().unwrap().rel());
        assert_eq!(fs::read(&path)?, raw);
        // Another mail reader changes flags between attempts.
        fs::rename(
            &path,
            path.with_file_name(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .replace("2,S", "2,FS"),
            ),
        )?;
        transfer.transfer_from_remote(&mut server, &row, &loc, None).await?;
        assert_eq!(maildir::list(&archive.path)?.len(), 1);
        assert_eq!(server.moves, vec![("INBOX".into(), 7, "Trash".into()); 2]);
        assert!(store.folder_of(row.id)?.is_none());
        set_stamp(archive, stamp)?;
        store.scan_local(archive)?;
        let archived = store.list(&[folder.id])?.pop().unwrap();
        assert_eq!(store.load_body(archived.id)?.unwrap(), raw);
        assert_eq!(archived.flags, store::SEEN | store::FLAGGED);
        Ok(())
    }

    #[tokio::test]
    async fn retry_copy_after_reopen_before_and_after_indexing() -> Result<()> {
        let (temp, ctx, store, _, _, _) = fixture();
        let paths = &ctx.paths;
        accounts::create_local(paths, "Source", &temp.path().join("Source"))?;
        let cfg = accounts::create_local(paths, "Disk", &temp.path().join("Disk"))?;
        let (src, dest) = (&cfg.local[0], &cfg.local[1]);
        let raw = b"Message-ID: <shared@example.test>\r\nSubject: Meeting\r\n\r\nFirst version";
        let changed =
            b"Message-ID: <shared@example.test>\r\nSubject: Meeting\r\n\r\nUpdated agenda";
        fs::write(src.path.join("new/first"), raw)?;
        fs::write(src.path.join("new/second"), changed)?;
        store.scan_local(src)?;
        store.scan_local(dest)?;
        let folder = store
            .folders()?
            .into_iter()
            .find(|f| f.account == dest.name)
            .unwrap();
        let rows = store.list(&[store.folder_named(&src.name, "INBOX")?.unwrap()])?;
        let first = rows
            .iter()
            .find(|r| store.load_body(r.id).unwrap().as_deref() == Some(raw.as_slice()))
            .unwrap();
        let other = rows.iter().find(|r| r.id != first.id).unwrap();
        let copy = ArchiveTransfer {
            paths,
            store: &store,
            destination: &folder,
            archive: dest,
            moving: false,
        };
        copy.transfer(first).await?;
        drop(store);
        // Simulate closing mid-batch, before indexing or starting the second message.
        let file = maildir::list(&dest.path)?.pop().unwrap();
        fs::rename(
            dest.path.join(file.rel()),
            dest.path.join(file.with_flags(store::SEEN).rel()),
        )?;
        let store = Store::open(paths)?;
        let copy = ArchiveTransfer {
            paths,
            store: &store,
            destination: &folder,
            archive: dest,
            moving: false,
        };
        copy.transfer(first).await?;
        copy.transfer(other).await?;
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(2000);
        set_stamp(dest, stamp)?;
        store.scan_local(dest)?;
        assert!(
            store
                .state(
                    &dest.name,
                    &store::local::archive_pending_key(folder.id, &store::digest(raw))
                )?
                .is_none()
        );
        // Older archives also have arbitrary filenames. Find them by the indexed digest.
        fs::rename(
            dest.path.join(file.with_flags(store::SEEN).rel()),
            dest.path.join(crate::maildir::fixture_name("cur/old-name:2,S")),
        )?;
        set_stamp(dest, stamp)?;
        store.scan_local(dest)?;
        copy.transfer(first).await?;
        copy.transfer(other).await?;
        assert_eq!(maildir::list(&dest.path)?.len(), 2);
        assert_eq!(fs::read(dest.path.join(crate::maildir::fixture_name("cur/old-name:2,S")))?, raw);
        assert_eq!(store.archive_matches(folder.id, &store::digest(raw))?, [crate::maildir::fixture_name("cur/old-name:2,S")]);
        assert_eq!(maildir::list(&src.path)?.len(), 2);
        Ok(())
    }

    #[test]
    fn delivery_is_indexed_after_restart_even_with_an_unchanged_timestamp() -> Result<()> {
        let (temp, ctx, store, inbox, _, _) = fixture();
        let cfg = accounts::create_local(&ctx.paths, "Disk", &temp.path().join("Disk"))?;
        let archive = &cfg.local[0];
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(3000);
        set_stamp(archive, stamp)?;
        store.scan_local(archive)?;
        let folder = store.folders()?.into_iter().find(|f| f.account == archive.name).unwrap();
        let raw = b"Subject: Archive fixture\r\n\r\nComplete message";
        store.insert_headers(inbox, &[store::parse_header(7, raw, None, raw.len() as u32, 0)])?;
        let row = store.list(&[inbox])?.pop().unwrap();
        ArchiveTransfer {
            paths: &ctx.paths,
            store: &store,
            destination: &folder,
            archive,
            moving: false,
        }
        .deliver(&row, raw)?;
        drop(store);
        set_stamp(archive, stamp)?;
        let store = Store::open(&ctx.paths)?;
        assert!(store.scan_local(archive)?);
        assert!(!store.scan_local(archive)?);
        let rows = store.list(&[folder.id])?;
        assert_eq!(rows.len(), 1);
        assert_eq!(store.load_body(rows[0].id)?.unwrap(), raw);

        // A rename by another reader can land in the same clock tick as a scan.
        let recent = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        set_stamp(archive, recent)?;
        assert!(!store.scan_local(archive)?);
        let file = maildir::list(&archive.path)?.pop().unwrap();
        fs::rename(archive.path.join(file.rel()), archive.path.join(file.with_flags(store::SEEN).rel()))?;
        set_stamp(archive, recent)?;
        assert!(store.scan_local(archive)?);
        assert_eq!(store.row(rows[0].id)?.unwrap().flags, store::SEEN);
        Ok(())
    }

    #[tokio::test]
    async fn copy_and_move_between_attached_maildirs() -> Result<()> {
        let (temp, ctx, store, _, _, _) = fixture();
        let paths = &ctx.paths;
        accounts::create_local(paths, "First", &temp.path().join("first"))?;
        let cfg = accounts::create_local(paths, "Second", &temp.path().join("second"))?;
        let (src, dest) = (&cfg.local[0], &cfg.local[1]);
        let source = src.path.join("new/original");
        let raw = b"Subject: Example\r\n\r\nOriginal MIME";
        fs::write(&source, raw)?;
        store.scan_local(src)?;
        store.scan_local(dest)?;
        let folder = store
            .folders()?
            .into_iter()
            .find(|f| f.account == dest.name)
            .unwrap();
        let row = store
            .list(&[store.folder_named(&src.name, "INBOX")?.unwrap()])?
            .pop()
            .unwrap();
        let mut transfer = ArchiveTransfer {
            paths,
            store: &store,
            destination: &folder,
            archive: dest,
            moving: false,
        };
        transfer.transfer(&row).await?;
        assert!(source.exists());
        transfer.moving = true;
        fs::rename(&dest.path, temp.path().join("unmounted"))?;
        assert!(transfer.transfer(&row).await.is_err());
        assert!(source.exists());
        fs::rename(temp.path().join("unmounted"), &dest.path)?;
        transfer.transfer(&row).await?;
        assert!(!source.exists());
        let copies = maildir::list(&dest.path)?;
        assert_eq!(copies.len(), 1);
        for entry in copies {
            assert_eq!(fs::read(dest.path.join(entry.rel()))?, raw);
        }
        Ok(())
    }
}
