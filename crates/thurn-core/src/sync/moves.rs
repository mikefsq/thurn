//! UIDPLUS fallback for servers without MOVE. A message header is not a copy receipt.
use super::*;

#[derive(Debug)]
struct Held(String);
impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Held {}

pub(super) fn held(ctx: &Ctx, result: Result<()>) -> Result<bool> {
    match result {
        Err(e) if e.is::<Held>() => {
            ctx.error(e);
            Ok(true)
        }
        other => other.map(|_| false),
    }
}

fn uncertain(t: &CapturedTarget, to: &str) -> Held {
    Held(format!("Could not confirm the move to {to}. The message was kept in {}.", t.name))
}

impl Link {
    fn move_lock(&self) -> Result<Option<store::AccountLock>> {
        let dir = self.paths.data_dir.join("imap-moves");
        crate::platform::permissions::private_dir().recursive(true).create(&dir)?;
        store::lock_account(&dir, &self.acct.name)
    }

    pub(super) async fn expunge_uid(&mut self, t: &CapturedTarget) -> Result<()> {
        anyhow::ensure!(
            self.c.uidplus,
            Held("This IMAP server cannot safely delete a single message.".into())
        );
        self.check_epoch(&t.name, t.epoch()?).await?;
        self.store_op(&t.uid.to_string(), "+", &flag_names(store::DELETED)).await?;
        self.c.session.run_command_and_check_ok(format!("UID EXPUNGE {}", t.uid)).await?;
        Ok(())
    }

    pub(super) async fn move_to(&mut self, t: &CapturedTarget, to: &str, explicit: bool) -> Result<()> {
        anyhow::ensure!(
            self.c.move_cmd || self.c.uidplus,
            Held("This IMAP server cannot safely move a single message.".into())
        );
        self.check_epoch(&t.name, t.epoch()?).await?;
        if self.c.move_cmd {
            // A reconnect may advertise MOVE after an earlier COPY lost its reply.
            if !explicit {
                anyhow::ensure!(!Store::open_reader(&self.paths)?.copy_pending(t.id)?, uncertain(t, to));
            }
            self.c.session.uid_mv(t.uid.to_string(), to).await?;
            return Ok(());
        }
        let _lock = self.move_lock()?.context("Another IMAP move is in progress")?;
        let db = Store::open_index(&self.paths, false)?;
        anyhow::ensure!(db.begin_copy(t, to, explicit)?, uncertain(t, to));
        let receipt = imap::object_ids::copy_uid(&mut self.c.session, t.uid, to).await;
        db.record_copy(t.id, receipt.as_ref().ok().copied())?;
        receipt.map_err(|e| e.context(uncertain(t, to)))?;
        // Leave the receipt until the caller retires the local source row.
        self.expunge_uid(t).await
    }

    pub(super) async fn recover_moves(&mut self, ctx: &Ctx, db: &mut Store) -> Result<()> {
        let Some(_lock) = self.move_lock()? else { return Ok(()) };
        for (t, to, receipt) in db.unfinished_copies(&ctx.acct.name)? {
            let valid = match receipt {
                Some((epoch, uid)) if self.c.uidplus && db.still_current(&t)? => {
                    // A missing mailbox or rejected FETCH cannot prove a copy.
                    // Preserve the receipt on transport failure for the next connection.
                    let verified: Result<bool> = async {
                        Ok(self.select(&to).await?.uid_validity == Some(epoch)
                            && imap::object_ids::has_uid(&mut self.c.session, uid).await?
                            && self.select(&t.name).await?.uid_validity == Some(t.epoch()?))
                    }
                    .await;
                    match verified {
                        Err(e) if matches!(e.downcast_ref(), Some(async_imap::error::Error::No(_))) => false,
                        other => other? && db.still_current(&t)?,
                    }
                }
                _ => false,
            };
            if !valid {
                db.record_copy(t.id, None)?;
                ctx.error(uncertain(&t, &to));
                continue;
            }
            self.expunge_uid(&t).await?;
            if db.move_source(t.folder, t.uid, &to)? == Some(t.id) {
                db.finish_move(t.id)?;
            } else {
                db.retire_archive_source(t.id, t.folder, t.uid, None)?;
            }
        }
        Ok(())
    }
}
