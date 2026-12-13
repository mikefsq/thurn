//! IMAP OBJECTIDs describe server objects independently of folder-local UIDs.
use super::*;
use crate::imap::object_ids::MessageIds;

impl Store {
    pub(crate) fn imap_mailbox_id(&self, folder: i64) -> Result<Option<String>> {
        Ok(self.db.query_row(
            "SELECT imap_mailbox_id FROM folders WHERE id=?1",
            [folder],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn set_imap_mailbox_id(&self, folder: i64, id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE folders SET imap_mailbox_id=?2 WHERE id=?1 AND imap_mailbox_id IS NOT ?2",
            params![folder, id],
        )?;
        Ok(())
    }

    pub(crate) fn missing_imap_ids(
        &self,
        folder: i64,
        before: i64,
        limit: usize,
    ) -> Result<Vec<u32>> {
        let mut q = self.db.prepare(
            "SELECT uid FROM messages WHERE folder_id=?1 AND uid<?2 AND imap_email_id IS NULL ORDER BY uid DESC LIMIT ?3",
        )?;
        let mut ids = q
            .query_map(params![folder, before, i64::try_from(limit)?], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.reverse(); // uid_set takes sorted UIDs.
        Ok(ids)
    }

    pub(crate) fn save_imap_ids(
        &self,
        folder: i64,
        epoch: u32,
        mailbox: &str,
        ids: &[MessageIds],
    ) -> Result<()> {
        self.transaction(|s| {
            anyhow::ensure!(
                s.folder_state(folder)?.uidvalidity == epoch
                    && s.imap_mailbox_id(folder)?.as_deref() == Some(mailbox),
                "Mailbox changed during IMAP object ID fetch"
            );
            let mut q = s.db.prepare(
                "UPDATE messages SET imap_email_id=?3, imap_thread_id=?4
                                      WHERE folder_id=?1 AND uid=?2 AND imap_email_id IS NULL",
            )?;
            for id in ids {
                q.execute(params![folder, id.uid, id.email, id.thread])?;
            }
            Ok(())
        })
    }
}

#[test]
fn backfill_preserves_local_rows_and_checks_uidvalidity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = crate::Paths {
        config_file: dir.path().join("config.toml"),
        data_dir: dir.path().into(),
    };
    let mut store = Store::open(&paths)?;
    let folder = store.upsert_folder("work", "INBOX", None, Some("inbox"), true)?;
    store.set_folder_state(
        folder,
        FolderState {
            uidvalidity: 8,
            ..Default::default()
        },
    )?;
    store.set_imap_mailbox_id(folder, "Box")?;
    let headers: Vec<_> = (1..=3)
        .map(|uid| parse_header(uid, b"Subject: fixture\r\n\r\n", None, 0, 0))
        .collect();
    store.insert_headers(folder, &headers)?;
    let old = store.ids_for_uids(folder, &[1, 2, 3])?;
    assert_eq!(store.missing_imap_ids(folder, i64::MAX, 2)?, [2, 3]);
    let ids = [MessageIds {
        uid: 3,
        email: "Abc".into(),
        thread: None,
    }];
    assert!(store.save_imap_ids(folder, 7, "Box", &ids).is_err());
    assert!(store.save_imap_ids(folder, 8, "OtherBox", &ids).is_err());
    assert_eq!(store.missing_imap_ids(folder, i64::MAX, 2)?, [2, 3]);
    store.save_imap_ids(folder, 8, "Box", &ids)?;
    assert_eq!(store.missing_imap_ids(folder, i64::MAX, 2)?, [1, 2]);
    assert_eq!(old, store.ids_for_uids(folder, &[1, 2, 3])?);
    store.reset_folder(folder)?;
    assert!(store.imap_mailbox_id(folder)?.is_none());
    Ok(())
}
