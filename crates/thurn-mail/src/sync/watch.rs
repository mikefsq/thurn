use super::*;

/// Wake each account's syncer when its part of the Maildir changes (each
/// account's mail folder, wherever its `mail_dir` puts it).
pub(super) fn watch_maildir(cfg: &Config, paths: &Paths, accounts: &HashMap<String, Handles>) -> Result<impl Send + use<>> {
    let _location = store::rename::location_lock(paths, false)?;
    let dirs = if paths.config_file.try_exists()? { Some(paths.mail_locations()?.0) } else { None };
    // Route each filesystem event to the account owning the first path component.
    let own: Vec<(std::path::PathBuf, UnboundedSender<Kick>)> = cfg
        .accounts
        .iter()
        .filter_map(|a| {
            let dir = match &dirs {
                Some(dirs) => dirs.get(&a.name)?.clone(),
                None => paths.mail().join(a.maildir_leaf()),
            };
            Some((dir, accounts.get(&a.name)?.kick.clone()))
        })
        .collect();
    for (dir, _) in &own {
        crate::platform::permissions::private_dir().recursive(true).create(dir)?;
    }
    #[cfg(target_os = "macos")]
    let fallback = macos::watch(&own)?;
    let events = watch_events(own);
    #[cfg(target_os = "macos")]
    return Ok((fallback, events.map_err(|e| log::warn!("Maildir FSEvents unavailable: {e}")).ok()));
    #[cfg(not(target_os = "macos"))]
    events
}

fn watch_events(own: Vec<(std::path::PathBuf, UnboundedSender<Kick>)>) -> Result<notify::RecommendedWatcher> {
    use notify::{EventKind, Watcher, event::{CreateKind, ModifyKind, RenameMode}};
    let watched: Vec<_> = own.iter().map(|(d, _)| d.clone()).collect();
    // Ignore read events so scanning the Maildir cannot wake the syncer again.
    let config = notify::Config::default().with_event_kinds(notify::EventKindMask::CORE);
    let mut w = notify::RecommendedWatcher::new(move |res: notify::Result<notify::Event>| {
        let ev = match res {
            Ok(ev) if !ev.need_rescan() => ev,
            // An overflow can omit both paths and individual events. Wake
            // each account once and let the normal scan skip unchanged folders.
            _ => {
                for (_, tx) in &own { let _ = tx.send(Kick::Local); }
                return;
            }
        };
        if matches!(ev.kind, notify::EventKind::Access(_)) {
            return;
        }
        for (i, p) in ev.paths.iter().enumerate() {
            let Some((relative, tx)) = own.iter().find_map(|(root, tx)| {
                p.strip_prefix(root).ok().map(|relative| (relative, tx))
            }) else { continue };
            // Only directory names within this account identify Maildir staging.
            // After cur/ or new/ the remaining component is a message filename.
            let staged = relative.iter().take_while(|c| *c != "cur" && *c != "new").any(|c| c == "tmp");
            if staged { continue; }
            #[cfg(target_os = "macos")]
            if macos::ignore_event(ev.kind, relative, p) { continue; }
            // Windows reports FILE_ACTION_MODIFIED on cur/new and their
            // ancestors during delivery. Keep in-place message edits and
            // let the create, rename and remove events track membership.
            if cfg!(windows)
                && matches!(ev.kind, EventKind::Modify(ModifyKind::Any))
                && !relative.parent().is_some_and(|d| d.ends_with("cur") || d.ends_with("new"))
            {
                continue;
            }
            // Ignore only the destination of our own publication. A move out
            // of cur/new, flag rename or deletion must still trigger a scan.
            let published = match ev.kind {
                EventKind::Create(CreateKind::File) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => true,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => i == 1,
                _ => false,
            };
            if published && crate::maildir::just_downloaded(p) { continue; }
            let _ = tx.send(Kick::Local);
        }
    }, config)?;
    for d in watched {
        w.watch(&d, notify::RecursiveMode::Recursive)?;
    }
    Ok(w)
}

// FSEvents can coalesce successive timestamp-only changes to one file.
// Poll just the outbox signal on macOS so a scheduled send wakes promptly.
#[cfg(target_os = "macos")]
pub(super) type SignalWatcher = notify::PollWatcher;
#[cfg(not(target_os = "macos"))]
pub(super) type SignalWatcher = notify::RecommendedWatcher;

pub(super) fn watch_outbox(paths: &Paths, tx: tokio::sync::watch::Sender<()>) -> Result<SignalWatcher> {
    watch_signal(paths, Store::OUTBOX_SIGNAL, tx)
}

/// Windows GIO misses timestamp-only changes to an existing signal file.
/// Use the same native file notifications as the outbox scheduler.
#[cfg(windows)]
pub type CalendarWatch = notify::RecommendedWatcher;

#[cfg(windows)]
pub fn watch_calendar(paths: &Paths) -> Result<(CalendarWatch, tokio::sync::watch::Receiver<()>)> {
    let (tx, changes) = tokio::sync::watch::channel(());
    Ok((watch_signal(paths, Store::CALENDAR_SIGNAL, tx)?, changes))
}

fn watch_signal(paths: &Paths, name: &'static str, tx: tokio::sync::watch::Sender<()>) -> Result<SignalWatcher> {
    use notify::Watcher;
    let path = paths.data_dir.join(name);
    crate::platform::permissions::signal_file(&path)?;
    let mut sender = Some(tx);
    let mut watcher = SignalWatcher::new(move |event: notify::Result<notify::Event>| {
        // Losing the signal file invalidates a file watch. Closing the channel
        // wakes listeners and enables their read-only fallback.
        match event {
            Err(e) => {
                log::warn!("{name} notification: {e}");
                sender.take();
            }
            Ok(ev) if matches!(ev.kind, notify::EventKind::Remove(_) |
                notify::EventKind::Modify(notify::event::ModifyKind::Name(_))) => {
                sender.take();
            }
            Ok(_) => if let Some(tx) = &sender { tx.send_replace(()); },
        }
    }, notify::Config::default().with_poll_interval(Duration::from_secs(1)))?;
    watcher.watch(&path, notify::RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

#[cfg(test)]
#[tokio::test]
async fn scheduled_draft_wakes_a_waiting_outbox() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().to_owned(), config_file: dir.path().join("config.toml") };
    let store = Store::open(&paths)?;
    let (tx, mut changes) = tokio::sync::watch::channel(());
    let _watcher = watch_outbox(&paths, tx)?;
    for _ in 0..2 {
        store.signal(Store::OUTBOX_SIGNAL);
        tokio::time::timeout(Duration::from_secs(3), changes.changed()).await??;
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn outbox_coalesces_notifications_and_falls_back_when_the_signal_disappears() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().to_owned(), config_file: dir.path().join("config.toml") };
    let store = Store::open(&paths)?;
    let (tx, mut changes) = tokio::sync::watch::channel(());
    let _watcher = watch_outbox(&paths, tx)?;
    for _ in 0..3 { store.signal(Store::OUTBOX_SIGNAL); }
    tokio::time::timeout(Duration::from_secs(4), changes.changed()).await??;
    std::fs::remove_file(paths.data_dir.join(Store::OUTBOX_SIGNAL))?;
    tokio::time::timeout(Duration::from_secs(4), async {
        while changes.changed().await.is_ok() {}
    }).await?;
    assert!(changes.has_changed().is_err());
    Ok(())
}
