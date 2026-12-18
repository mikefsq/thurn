use super::*;

pub(super) async fn scheduler(ctx: Ctx, settings: tokio::sync::watch::Receiver<Arc<Config>>, mut stop: tokio::sync::watch::Receiver<()>, mut changes: tokio::sync::watch::Receiver<()>) {
    let mut processed = false;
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
            Err(e) => { ctx.error(format!("Outbox: {e:#}")); 30 }
        };
        // An immediate deadline after processing means a busy lock or a
        // failed filing operation. Never spin or cancel a send in flight.
        if delay > 0 || processed {
            let secs = if delay == 0 { 30 } else { delay };
            tokio::select! {
                _ = stop.changed() => return,
                _ = changes.changed(), if watching => {},
                _ = connection.changed() => {},
                _ = sleep(Duration::from_secs(secs as u64)) => {},
            }
            processed = false;
            continue;
        }
        if stop.has_changed().unwrap_or(true) || !ctx.network.online() { continue; }
        processed = true;
        let cfg = settings.borrow().clone();
        match crate::store::outbox::process(&cfg, &ctx.acct, &ctx.paths, &ctx.network).await {
            Ok(notes) if !notes.is_empty() => {
                for note in notes {
                    match note {
                        Ok(message) => ctx.status(message),
                        Err(error) => ctx.error(error),
                    }
                }
                if let Ok(Some((folder, _))) = Store::open(&ctx.paths).and_then(|s| s.special_folder(&ctx.acct.name, "drafts")) {
                    ctx.send(Event::Changed(folder));
                }
            }
            Ok(_) => {}
            Err(e) => ctx.error(format!("Outbox: {e:#}")),
        }
    }
}
