use super::*;

pub(super) async fn scheduler(ctx: Ctx, settings: tokio::sync::watch::Receiver<Arc<Config>>, mut stop: tokio::sync::watch::Receiver<()>, mut changes: tokio::sync::watch::Receiver<()>) {
    let mut retry_delay = 0;
    loop {
        let mut connection = tokio::select! {
            biased;
            _ = stop.changed() => return,
            connection = ctx.network.connected() => connection,
        };
        // Subscribe before reading, so a schedule committed during the lookup
        // cannot be missed. A lost watcher falls back to a read-only check.
        changes.borrow_and_update();
        let watching = changes.has_changed().is_ok();
        let fallback = if watching { 3600 } else { 30 };
        let due = tokio::task::block_in_place(|| {
            Store::open_reader(&ctx.paths).and_then(|s| crate::store::outbox::next_due(&s, &ctx.acct.name))
        });
        let delay = match due {
            Ok(None) => fallback,
            Ok(Some(at)) => at.saturating_sub(jiff::Timestamp::now().as_second()).clamp(0, fallback),
            Err(e) => { ctx.error_detail("Outbox failed", format!("Outbox: {e:#}")); 30 }
        };
        // Respect a new deadline published by the other worker. Only retry
        // quickly if the lock was busy and work is still due.
        if delay > 0 || retry_delay > 0 {
            let secs = if delay == 0 { retry_delay } else { delay };
            tokio::select! {
                _ = stop.changed() => return,
                _ = changes.changed(), if watching => {},
                _ = connection.changed() => {},
                _ = sleep(Duration::from_secs(secs as u64)) => {},
            }
            retry_delay = 0;
            continue;
        }
        if stop.has_changed().unwrap_or(true) || !ctx.network.online() { continue; }
        retry_delay = 30; // Avoid spinning on failed filing or a missing draft.
        let cfg = settings.borrow().clone();
        match crate::store::outbox::process(&cfg, &ctx.acct, &ctx.paths, &ctx.network).await {
            Ok(None) => retry_delay = 1,
            Ok(Some(notes)) if !notes.is_empty() => {
                for note in notes {
                    match note {
                        Ok(message) => ctx.status_detail("Outbox action completed", message),
                        Err(error) => ctx.error(error),
                    }
                }
                if let Ok(Some((folder, _))) = Store::open(&ctx.paths).and_then(|s| s.special_folder(&ctx.acct.name, "drafts")) {
                    ctx.send(Event::Changed(folder));
                }
            }
            Ok(_) => {}
            Err(e) => ctx.error_detail("Outbox failed", format!("Outbox: {e:#}")),
        }
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_outbox_retries_without_waiting_for_another_notification() -> Result<()> {
    use tokio::sync::watch;
    let (_dir, ctx, _store, _, _, events) = maildir_tests::fixture();
    // Recovery of a stale claim produces a notice without contacting a server.
    let db = rusqlite::Connection::open(ctx.paths.db())?;
    db.execute("INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('a','m','digest',1,'claimed')", [])?;
    let dir = ctx.paths.data_dir.join("outbox");
    std::fs::create_dir_all(&dir)?;
    let lock = store::lock_account(&dir, "a")?.unwrap();
    let (_settings, settings) = watch::channel(Arc::new(toml::from_str("")?));
    let (_stop, stop) = watch::channel(());
    let (_changes, changes) = watch::channel(());
    let mut worker = std::pin::pin!(scheduler(ctx, settings, stop, changes));
    // Poll through the initial busy pass and into the retry timer.
    assert!(futures::poll!(&mut worker).is_pending());
    assert!(events.try_recv().is_err());
    drop(lock);
    tokio::select! {
        _ = &mut worker => panic!("scheduler stopped"),
        notice = tokio::task::spawn_blocking(move || events.recv_timeout(Duration::from_secs(8))) => {
            assert!(matches!(notice??, Event::Error(e) if e.contains("Interrupted submission")));
        }
    }
    Ok(())
}
