use super::*;

/// Maildir writes from this worker also wake the watcher. Coalesce those
/// notifications without delaying push, manual checks or the fallback poll.
pub(super) async fn wait_for_check(
    kicks: &mut UnboundedReceiver<Kick>,
    local_pending: &mut bool,
    local_check: Instant,
    next_poll: Instant,
) -> bool {
    loop {
        tokio::select! {
            _ = sleep_until(next_poll) => return true,
            _ = sleep_until(local_check), if *local_pending => return true,
            kick = kicks.recv() => match kick {
                Some(Kick::Local) => *local_pending = true,
                Some(Kick::All | Kick::Mail | Kick::Folder(_)) => return true,
                None => return false,
            }
        }
    }
}

pub(crate) async fn run_syncer(ctx: &Ctx, kicks: &mut UnboundedReceiver<Kick>, once: bool, attempt: &mut u32, connection: &mut tokio::sync::watch::Receiver<bool>) -> Result<()> {
    ctx.status("connecting (JMAP)");
    ctx.network.check()?;
    let mut remote = JmapRemote::connect(&ctx.acct, &ctx.paths).await?;
    let mut store = Store::open(&ctx.paths)?;
    let mut queue = Backfill::default();
    let mut mailboxes = MailboxCache::default();
    'sync: loop {
        ctx.network.check()?;
        while kicks.try_recv().is_ok() {}
        let mut folders = match ctx.network.read(sync_mailboxes(ctx, &remote.client, &mut store, &mut mailboxes)).await {
            Err(e) if e.is::<metadata::RejectedRead>() => {
                remote.renew(ctx, &mut queue).await?;
                ctx.network.read(sync_mailboxes(ctx, &remote.client, &mut store, &mut mailboxes)).await.map_err(sign_in_error)?
            }
            result => result?,
        };
        ctx.send(Event::Folders);
        push_local(ctx, &mut remote, &mut store).await?;
        match sync_emails(ctx, &*remote.client.clone(), &mut remote, &mut store, &folders).await {
            Err(e) if e.is::<metadata::RejectedRead>() => {
                remote.renew(ctx, &mut queue).await?;
                sync_emails(ctx, &*remote.client.clone(), &mut remote, &mut store, &folders).await.map_err(sign_in_error)?;
            }
            result => result?,
        }
        ctx.network.check()?;
        crate::actions::apply_blocked(&mut remote, &mut store, &ctx.acct.name).await;
        crate::rules::apply_new(&mut remote, &mut store, &ctx.paths, &ctx.acct.name).await;

        // Resume in-flight downloads in their original folder after a push.
        if !queue.active.is_empty() {
            if let Some(index) = folders.iter().position(|(fid, _, _)| Some(*fid) == queue.folder) {
                folders[..=index].rotate_right(1);
            } else {
                queue = Backfill::default();
            }
        }
        let whole_messages = ctx.acct.sync.attachments == crate::config::Attachments::All;
        let mut local_pending = false;
        let next_poll = Instant::now() + ctx.acct.sync.poll_interval;
        let local_check = Instant::now() + Duration::from_secs(30);
        let mut retry_at = None;
        let mut waiting = 0;
        for (fid, name, _) in &folders {
            let mut refreshed = false;
            loop {
                let batch = tokio::select! {
                    // Part-by-part assembly keeps its own state until a page is saved.
                    wake = wait_for_check(kicks, &mut local_pending, local_check, next_poll),
                        if !once && whole_messages => {
                        queue.ready.commit(ctx, &store, *fid, name, &mut queue.progress)?;
                        if !wake { return Ok(()); }
                        store.flush()?;
                        ctx.send(Event::Changed(*fid));
                        continue 'sync;
                    }
                    result = ctx.network.read(fetch_bodies(ctx, &remote.client, &remote.downloader, &mut store, *fid, name, &mut queue)) => result,
                };
                if batch.as_ref().is_err_and(|e| e.is::<crate::sync::network::NetworkChanged>()) {
                    queue.ready.commit(ctx, &store, *fid, name, &mut queue.progress)?;
                }
                match batch {
                    Ok(0) => break,
                    Ok(_) => {
                        refreshed = false;
                        if !once && !whole_messages
                            && (!kicks.is_empty() || Instant::now() >= next_poll) {
                            continue 'sync;
                        }
                    }
                    Err(error) if unauthorized(&error) && !refreshed => {
                        remote.renew(ctx, &mut queue).await?;
                        refreshed = true;
                    }
                    Err(error) => return Err(sign_in_error(error).context("JMAP download message bodies")),
                }
            }
            if let (Some(t), count) = store.body_retry_status(*fid, ctx.acct.sync.bodies.since(), ctx.acct.sync.max_body_size, whole_messages)? {
                waiting += count;
                retry_at = Some(retry_at.map_or(t, |previous: i64| previous.min(t)));
            }
        }
        *attempt = 0;
        if retry_at.is_some() {
            if once { bail!("JMAP body downloads pending retry"); }
            ctx.checked(format!("Mail checked. Message downloads pending retry: {waiting}"));
        } else {
            ctx.checked("up to date");
        }
        if once { return Ok(()); }
        if local_pending { continue; }
        let wait = retry_at.map(|t| Duration::from_secs((t - jiff::Timestamp::now().as_second()).max(1) as u64))
            .unwrap_or(ctx.acct.sync.poll_interval);
        let keep_running = crate::sync::cache::wait(async {
            tokio::select! {
                _ = connection.changed() => anyhow::bail!(crate::sync::network::NetworkChanged),
                kick = kicks.recv() => if kick.is_none() { return Ok(false); },
                _ = sleep_until(next_poll.min(Instant::now() + wait)) => {}
            }
            Ok(true)
        }, || {
            store.release_idle_memory();
            remote.release_idle_memory();
        }).await?;
        if !keep_running { return Ok(()); }
    }
}

/// EventSource covers all folders. A replacement stream cannot tell us which
/// changes were missed while disconnected, so catch up from the durable cursor.
pub(crate) async fn pusher(ctx: Ctx, kick: UnboundedSender<Kick>) {
    crate::sync::supervise::push_worker(ctx, kick, None).await;
}

pub(crate) const PUSH_IDLE: Duration = Duration::from_secs(PING * 5 / 2);
/// Largest push event held while waiting for its end. Real ones are a few hundred bytes.
const MAX_PUSH_EVENT: usize = 4 << 20;

pub(crate) async fn run_pusher(ctx: &Ctx, kick: &UnboundedSender<Kick>, attempt: &mut u32, connected: &mut bool, idle: Duration) -> Result<()> {
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let calendars = ctx.acct.calendars_enabled() && ctx.acct.jmap_calendars();
    let mut stream = tokio::time::timeout(transport::TIMEOUT, client.events(calendars))
        .await.context("JMAP push connection timed out")??;
    let started = Instant::now();
    if std::mem::replace(connected, true) {
        log::info!(account = ctx.acct.name.as_str(); "JMAP push reconnected, checking for missed mail");
        if kick.send(Kick::All).is_err() { return Ok(()); }
        if calendars { ctx.send(Event::Calendar(ctx.acct.name.clone())); }
    }
    let mut parser = jmap_client::event_source::parser::EventParser::default();
    // The parser holds everything since the last complete event.
    let mut pending = 0;
    loop {
        let Some(n) = parser.filter_notification() else {
            let Ok(Ok(Some(bytes))) = tokio::time::timeout(idle, stream.chunk()).await else { break };
            pending += bytes.len();
            anyhow::ensure!(pending <= MAX_PUSH_EVENT, "JMAP push sent more than {} MiB without a complete event", MAX_PUSH_EVENT >> 20);
            parser.push_bytes(bytes.to_vec());
            continue;
        };
        pending = 0;
        match n {
            // jmap-client 0.4.5 decodes a comment-only SSE heartbeat as empty JSON.
            Err(jmap_client::Error::Parse(e)) if e.is_eof() && e.line() == 1 && e.column() == 0 => {}
            // Some servers end the stream with an untyped empty object. The
            // library discards the event name. Reconnect and reconcile rather
            // than skipping a possible change. Surface repeated bad streams.
            Err(jmap_client::Error::Parse(e)) if (*attempt == 0 || started.elapsed() >= Duration::from_secs(60))
                && e.is_data() && e.line() == 1 && e.column() == 2
                && e.to_string().starts_with("missing field `@type`") => {
                log::info!(account = ctx.acct.name.as_str(); "JMAP push received an untyped event, reconnecting");
                break;
            }
            Err(jmap_client::Error::Transport(_)) => break,
            Err(error) => return Err(error.into()),
            Ok(PushNotification::StateChange(changes)) => {
                use jmap_client::DataType;
                if calendars && (changes.has_type(DataType::Calendar) || changes.has_type(DataType::CalendarEvent)) {
                    ctx.send(Event::Calendar(ctx.acct.name.clone()));
                }
                if (changes.has_type(DataType::Email) || changes.has_type(DataType::Mailbox))
                    && kick.send(Kick::All).is_err() { return Ok(()); }
            }
            Ok(_) => {}
        }
    }
    // An endpoint that immediately closes each new stream must keep backing off.
    if started.elapsed() >= Duration::from_secs(60) { *attempt = 0; }
    Ok(())
}
