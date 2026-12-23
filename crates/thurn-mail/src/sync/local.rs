use super::{Cmd, Event, Kick};
use crate::{
    Paths,
    config::{Config, LocalMailbox},
    store::Store,
};
use anyhow::{Result, ensure};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

pub(super) async fn worker(
    local: LocalMailbox,
    paths: Paths,
    events: super::EventSender,
    mut commands: UnboundedReceiver<Cmd>,
    mut kicks: UnboundedReceiver<Kick>,
    once: bool,
) {
    let run = async {
        let store = tokio::task::block_in_place(|| Store::open(&paths))?;
        let mut cmd = None;
        let mut last_error = String::new();
        loop {
            if let Some(Cmd::BatchEnd(done)) = &cmd {
                let _ = done.send(());
                cmd = None;
            }
            let lock = loop {
                if let Some(lock) = crate::store::lock_account(&paths.data_dir, &local.name)? {
                    break lock;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let result: Result<bool> = tokio::task::block_in_place(|| {
                // A validation error must also release this command's receipt.
                let command = cmd.take();
                let cfg = Config::existing(&paths.config_file)?;
                if !cfg.local.iter().any(|a| a.name == local.name && a.path == local.path) {
                    return Ok(false);
                }
                crate::store::local::validate_root(&paths, &local.path)?;
                let mut changed = false;
                if let Some(c) = command {
                    let (c, saved) = c.split_receipt();
                    match c {
                        Cmd::SetFlag { id, flag, on } => store.local_flag(&local, id, flag, on)?,
                        Cmd::SetKeyword { id, keyword, on } => {
                            ensure!(
                                store.account_of(id)?.as_deref() == Some(&local.name),
                                "Wrong account"
                            );
                            store.set_keyword(id, &keyword, on)?;
                        }
                        Cmd::Act { id, source, target } => {
                            ensure!(store.folder_of(id)? == Some(source), "Message changed folders before move");
                            store.local_move(&local, id, &target)?;
                        }
                        Cmd::Folder(op) => store.local_folder_action(&local, &op)?,
                        Cmd::Complete(_) | Cmd::FetchBody(_) | Cmd::Preview(..) => {}
                        Cmd::Compose { reply, .. } => {
                            let _ = reply.send(Err("Choose an outgoing mail account".into()));
                        }
                        _ => anyhow::bail!("This operation requires a mail server"),
                    }
                    if let Some(saved) = saved { let _ = saved.send(()); }
                    changed = true;
                }
                // Local commands already update the index. Reconcile the
                // filesystem once when the queue drains, not per message.
                if (commands.is_empty() && store.scan_local(&local)?) || changed {
                    let _ = events.send(Event::Folders);
                }
                Ok(true)
            });
            drop(lock);
            match result {
                Err(e) => {
                    let message = format!("{}: {e:#}", local.display_name.as_deref().unwrap_or(&local.name));
                    if message != last_error {
                        let _ = events.send(Event::Error(message.clone()));
                    }
                    last_error = message;
                }
                Ok(false) => break,
                Ok(true) => last_error.clear(),
            }
            if once {
                break;
            }
            tokio::select! {
                c=commands.recv()=>match c {Some(c)=>cmd=Some(c),None=>break},
                k=kicks.recv()=>if k.is_none(){break},
                _=tokio::time::sleep(Duration::from_secs(10))=>{}
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(e) = run {
        let _ = events.send(Event::Error(format!("{}: {e:#}", local.display_name.as_deref().unwrap_or(&local.name))));
    }
    let _ = events.send(Event::Done(local.name));
}
