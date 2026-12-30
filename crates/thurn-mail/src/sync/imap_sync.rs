use super::*;

pub(super) const HEADER_QUERY: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE \
     BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-PRIORITY IMPORTANCE PRIORITY)])";
/// Retry without BODYSTRUCTURE when the server returns an unreadable structure. These messages
/// require a complete body download.
pub(super) const HEADER_QUERY_PLAIN: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE \
     BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-PRIORITY IMPORTANCE PRIORITY)])";
const HEADER_CHUNK: usize = 500;
/// After a failed chunk: retry in pieces this small.
pub(super) const HEADER_RETRY_CHUNK: usize = 50;
const BODY_BATCH_BYTES: u64 = 20 << 20;
/// Messages per body FETCH (fewer round trips for small mail).
const BODY_BATCH_MAX: usize = 1000;
/// Bytes a body batch may exceed twice its listed size by.
const BATCH_SLACK: u64 = 16 << 20;
/// Batches per fetch_bodies call; push wakeups are checked between calls.
const BODY_BATCHES_PER_CALL: usize = 8;
/// On push wakeups only this many recent messages get their flags rechecked
/// (servers without CONDSTORE, e.g. Exchange, would otherwise resend all flags).
const RECENT_FLAG_WINDOW: u32 = 2000;

pub(super) async fn run_syncer(
    ctx: &Ctx,
    kicks: &mut UnboundedReceiver<Kick>,
    once: bool,
    attempt: &mut u32,
    connection: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if ctx.acct.sync.headers == Window::None {
        ctx.status("sync disabled (headers = none)");
        return if once { Ok(()) } else { std::future::pending().await };
    }
    ctx.status("connecting");
    let mut link = ctx.network.read(Link::open(ctx)).await?;
    let mut store = Store::open(&ctx.paths)?;

    let (mut folders, mut complete) = list_folders(&mut link, &mut store, &ctx.acct).await?;
    ctx.send(Event::Folders);
    link.recover_moves(ctx, &mut store).await?;
    push_local(ctx, &mut link, &mut store).await?;
    // An intentionally unsubscribed folder makes the archive inventory incomplete,
    // but it isn't a failed mail check.
    let mut checked_all = true;
    for (id, name) in &folders {
        checked_all &= sync_folder_isolated(ctx, &mut link, &mut store, *id, name, true).await?;
    }
    store.record_inventory(&ctx.acct, complete && checked_all, folders.iter().map(|(id, _)| *id))?;
    if folders.is_empty() && !once { ctx.checked("up to date"); }
    // The cursor bounds each pass even if a requested UID has just been expunged.
    let mut backfill: VecDeque<_> = folders.iter().cloned().map(|(id, name)| (id, name, i64::MAX)).collect();
    let mut next_poll = Instant::now() + ctx.acct.sync.poll_interval;

    let mut progress = OfflineProgress::default();
    let mut pending: Vec<Kick> = Vec::new();
    loop {
        ctx.network.check()?;
        // Push wakeups first: new mail beats backfill.
        let mut wanted: Vec<Kick> = Vec::new();
        for k in pending.drain(..).chain(std::iter::from_fn(|| kicks.try_recv().ok())) {
            if !wanted.contains(&k) {
                wanted.push(k);
            }
        }
        // A one-shot sync has already listed and checked every folder. A slow
        // backfill must not requeue completed folders at each poll deadline.
        let full = full_check_due(once, next_poll, &wanted);
        if full || wanted.contains(&Kick::Local) {
            for fid in push_local(ctx, &mut link, &mut store).await? {
                if let Some(name) = folders.iter().find(|(i, _)| *i == fid).map(|(_, n)| n.clone())
                    && !wanted.contains(&Kick::Folder(name.clone()))
                {
                    wanted.push(Kick::Folder(name));
                }
            }
        }
        if full {
            (folders, complete) = list_folders(&mut link, &mut store, &ctx.acct).await?;
            ctx.send(Event::Folders);
            checked_all = true;
            for (id, name) in &folders {
                checked_all &= sync_folder_isolated(ctx, &mut link, &mut store, *id, name, true).await?;
                if !backfill.iter().any(|(i, _, _)| i == id) {
                    backfill.push_back((*id, name.clone(), i64::MAX));
                }
            }
            store.record_inventory(&ctx.acct, complete && checked_all, folders.iter().map(|(id, _)| *id))?;
            if folders.is_empty() && !once { ctx.checked("up to date"); }
            next_poll = Instant::now() + ctx.acct.sync.poll_interval;
        } else {
            for name in wanted.into_iter().filter_map(|k| if let Kick::Folder(n) = k { Some(n) } else { None }) {
                if let Some((id, name)) = folders.iter().find(|(_, n)| *n == name) {
                    checked_all &= sync_folder_isolated(ctx, &mut link, &mut store, *id, name, false).await?;
                    if !backfill.iter().any(|(i, _, _)| i == id) {
                        backfill.push_front((*id, name.clone(), i64::MAX));
                    }
                }
            }
        }

        if let Some((id, name, before)) = backfill.pop_front() {
            let next = if link.c.objectid && before > 0 {
                match backfill_object_ids(&mut link, &mut store, id, &name, before).await {
                    Ok(next) => next,
                    Err(e) => {
                        if !ctx.network.online() || network::interrupted(&e) { return Err(e); }
                        ctx.error_detail("IMAP object IDs failed", format!("{name}: IMAP object IDs: {e:#}"));
                        link.reconnect().await?;
                        0
                    }
                }
            } else { 0 };
            let bodies = fetch_bodies(ctx, &mut link, &mut store, id, &name, &mut progress).await?;
            if bodies > 0 {
                backfill.push_front((id, name, next));
            } else if next > 0 {
                backfill.push_back((id, name, next));
            } else if backfill.is_empty() && !once {
                if checked_all { ctx.checked("up to date"); } else { ctx.status("Some folders could not be checked"); }
            }
            continue;
        }

        *attempt = 0;
        if once {
            ctx.status("up to date");
            let _ = link.c.session.logout().await;
            return Ok(());
        }
        let keep_running = cache::wait(async {
            tokio::select! {
                _ = connection.changed() => anyhow::bail!(crate::sync::network::NetworkChanged),
                k = kicks.recv() => match k {
                    Some(kick) => pending.push(kick),
                    None => return Ok(false),
                },
                _ = sleep_until(next_poll) => {}
                _ = sleep(Duration::from_secs(600)) => { link.c.session.noop().await?; }
            }
            Ok(true)
        }, || store.release_idle_memory()).await?;
        if !keep_running { return Ok(()); }
    }
}

fn full_check_due(once: bool, next_poll: Instant, wanted: &[Kick]) -> bool {
    !once && (Instant::now() >= next_poll || wanted.iter().any(|k| matches!(k, Kick::Mail | Kick::All)))
}

#[tokio::test(start_paused = true)]
async fn slow_backfill_does_not_restart_a_one_shot_check() {
    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(!full_check_due(false, deadline, &[]));
    assert!(full_check_due(false, deadline, &[Kick::All]));
    assert!(full_check_due(false, deadline, &[Kick::Mail]));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(full_check_due(false, deadline, &[]));
    assert!(!full_check_due(true, deadline, &[]));
    assert!(!full_check_due(true, deadline, &[Kick::All]));
}

pub(super) async fn list_folders(link: &mut Link, store: &mut Store, acct: &Account) -> Result<(Vec<(i64, String)>, bool)> {
    let names = imap::replies::list(&mut link.c.session).await?;
    // Every account has INBOX. List without it is broken reply: keep cached folders.
    anyhow::ensure!(names.iter().any(|n| n.name().eq_ignore_ascii_case("INBOX")), "IMAP folder list has no INBOX");
    let roles: Vec<(String, Option<&str>)> = names
        .iter()
        .map(|n| {
            let name = n.name();
            let special = if name.eq_ignore_ascii_case("INBOX") {
                Some("inbox")
            } else {
                n.attributes().iter().find_map(|a| match a {
                    NameAttribute::Sent => Some("sent"),
                    NameAttribute::Drafts => Some("drafts"),
                    NameAttribute::Trash => Some("trash"),
                    NameAttribute::Junk => Some("junk"),
                    NameAttribute::Archive => Some("archive"),
                    NameAttribute::All => Some("all"),
                    NameAttribute::Flagged => Some("flagged"),
                    _ => None,
                })
            };
            (name.to_string(), acct.folders.role(name, special))
        })
        .collect();
    // Apply the same subscription filter to sync and display.
    let skip: std::collections::HashSet<&str> = if crate::actions::subscribed_only(store, &acct.name) {
        let l = imap::replies::lsub(&mut link.c.session).await?;
        crate::actions::unsubscribed(&roles, &l.iter().map(|n| n.name().to_string()).collect())
    } else {
        Default::default()
    };
    let mut keep = Vec::new();
    let mut out = Vec::new();
    for (n, (_, special)) in names.iter().zip(&roles) {
        let name = n.name();
        if acct.sync.exclude.iter().any(|e| e == name) || skip.contains(name) {
            continue;
        }
        let attrs = n.attributes();
        let selectable = !attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect));
        let special = *special;
        let id = store.upsert_folder(&acct.name, name, n.delimiter(), special, selectable)?;
        keep.push(id);
        if selectable {
            out.push((id, name.to_string()));
        }
    }
    store.retain_folders(&acct.name, &keep, &skip)?;  // Preserve local mail when its folder is unsubscribed.
    out.sort_by_key(|(_, n)| !n.eq_ignore_ascii_case("INBOX"));
    Ok((out, skip.is_empty()))
}

/// The keywords (tags) of a fetched message, space separated, sorted.
fn keywords_of(f: &Fetch) -> String {
    keywords(f.flags())
}

fn keywords<'a>(flags: impl Iterator<Item=Flag<'a>>) -> String {
    let mut v: Vec<String> = flags.filter_map(|fl| if let Flag::Custom(c) = fl { (!c.eq_ignore_ascii_case("$forwarded")).then(|| c.to_string()) } else { None }).collect();
    v.sort();
    v.dedup();
    v.join(" ")
}

fn flags_of(f: &Fetch) -> u8 {
    flag_bits(f.flags())
}

fn flag_bits<'a>(flags: impl Iterator<Item=Flag<'a>>) -> u8 {
    flags.fold(0, |acc, fl| {
        acc | match fl {
            Flag::Seen => store::SEEN,
            Flag::Custom(c) if c.eq_ignore_ascii_case("$forwarded") => store::FORWARDED,
            Flag::Answered => store::ANSWERED,
            Flag::Flagged => store::FLAGGED,
            Flag::Deleted => store::DELETED,
            Flag::Draft => store::DRAFT,
            _ => 0,
        }
    })
}

fn sorted(set: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut v: Vec<u32> = set.into_iter().collect();
    v.sort_unstable();
    v
}

/// Continue syncing other folders after a folder error unless the connection is lost.
async fn sync_folder_isolated(ctx: &Ctx, link: &mut Link, store: &mut Store, fid: i64, name: &str, full: bool) -> Result<bool> {
    ctx.network.check()?;
    let started = std::time::Instant::now();
    match sync_folder(ctx, link, store, fid, name, full).await {
        Ok(()) => {
            log::debug!(account = ctx.acct.name.as_str(), folder = name; "Folder synced in {:.1}s", started.elapsed().as_secs_f32());
            if store.folder_special(fid)?.as_deref() == Some("inbox") {
                crate::actions::apply_blocked(link, store, &ctx.acct.name).await;
                crate::rules::apply_new(link, store, &ctx.paths, &ctx.acct.name).await;
            }
            Ok(true)
        }
        Err(e) => {
            store.set_state(&ctx.acct.name, "archive.inventory", None)?;
            if !ctx.network.online() || network::interrupted(&e) { return Err(e); }
            ctx.error_detail("IMAP folder sync failed", format!("{name}: {}", brief(&e)));
            link.c.session.noop().await.context("connection lost")?;
            Ok(false)
        }
    }
}

/// Bring one folder's message list up to date. `full` also rechecks every
/// flag (without CONDSTORE) instead of only recent ones.
pub(super) async fn sync_folder(
    ctx: &Ctx,
    link: &mut Link,
    store: &mut Store,
    fid: i64,
    name: &str,
    full: bool,
) -> Result<()> {
    let mb = link.select(name).await?;
    let mut st = store.folder_state(fid)?;
    // A fresh or interrupted folder listing needs a full baseline.
    let uidvalidity = mb.uid_validity.unwrap_or(0);
    let replaced = if let Some(id) = &mb.mailbox_id {
        store.imap_mailbox_id(fid)?.is_some_and(|old| old != *id)
    } else { false };
    let fresh = st.uidvalidity == 0 || st.uidvalidity != uidvalidity || replaced;
    let mut changed = false;
    if st.uidvalidity != uidvalidity || replaced {
        // Zero identifies an uninitialized index whose cached files can still be relinked.
        if st.uidvalidity != 0 {
            ctx.folder_status(name, "mailbox identity changed, resyncing");
            store.reset_folder(fid)?;
        }
        st = FolderState { uidvalidity, ..Default::default() };
        changed = true;
    }
    let max_uid = store.max_uid(fid)?;

    // A wider header window can introduce older UIDs. Reuse the full
    // expunge check, including when the high-water mark hasn't changed.
    let account = ctx.acct.name.as_str();
    let marker = format!("imap.verified.{fid}");
    let saved = store.state(account, &marker)?;
    let next = mb.uid_next.unwrap_or(0);
    let seq = mb.highest_modseq.unwrap_or(0);
    let all = ctx.acct.sync.headers == Window::All;
    let window_key = format!("imap.window.{fid}");
    let window = format!("{:?}", ctx.acct.sync.headers);
    let rewindow = store.state(account, &window_key)?.as_deref() != Some(&window);
    let prefix = format!("{}:{}:{}:", st.uidvalidity, st.highestmodseq, st.server_exists);
    let previous = saved.as_deref().and_then(|v| v.strip_prefix(&prefix)).and_then(|v| v.parse::<u32>().ok());
    let verified = all && !fresh && link.c.condstore && st.highestmodseq > 0 && seq >= st.highestmodseq
        && previous.is_some_and(|v| v > max_uid && next >= v)
        && store.indexed_count(fid)? == st.server_exists as usize;
    // With no UID allocation and no drop in count, only flags can have changed.
    let stable_membership = verified && Some(next) == previous && mb.exists == st.server_exists;
    let unchanged = stable_membership && seq == st.highestmodseq;
    let mut delta = None;
    let mut expunged = None;
    let mut requests = 1; // SELECT
    let attempted_delta = verified && !stable_membership && link.c.qresync && seq > st.highestmodseq;
    if attempted_delta {
        requests += 1;
        if let Some(mut changes) = imap::object_ids::changes(&mut link.c.session, st.highestmodseq).await? {
            let mut added = sorted(changes.flags.iter().map(|(uid,_)| *uid).filter(|uid| *uid >= previous.unwrap_or(next)));
            added.dedup();
            let gone = vanished(store, fid, &mut changes.vanished)?;
            if st.server_exists as usize + added.len() == mb.exists as usize + gone.len()
                && (!added.is_empty() || Some(next) == previous)
                && added.last().is_none_or(|uid| *uid < next) {
                log::info!(account, folder = name; "IMAP QRESYNC: reason=modseq advanced added={} removed={} flags={}", added.len(), gone.len(), changes.flags.len());
                expunged = Some(gone);
                delta = Some((added, changes.flags));
            } else {
                log::warn!(account, folder = name; "IMAP inventory: reason=QRESYNC count mismatch");
            }
        } else {
            link.c.qresync = false;
            log::warn!(account, folder = name; "IMAP inventory: reason=QRESYNC refused or incomplete");
        }
    }
    let inventory = (full || attempted_delta) && max_uid > 0 && all && !stable_membership && delta.is_none();
    let new_uids: Vec<u32> = if stable_membership {
        let action = if unchanged { "skip" } else { "flags only" };
        log::debug!(account, folder = name; "IMAP {action}: reason=verified UIDNEXT and count unchanged modseq_changed={}", !unchanged);
        vec![]
    } else if let Some((added, _)) = &mut delta {
        std::mem::take(added)
    } else if inventory {
        let reason = if fresh { "new or replaced mailbox" } else if !verified { "no verifiable snapshot" } else { "mailbox changed" };
        log::info!(account, folder = name; "IMAP UID inventory: reason={reason}");
        requests += 1;
        let mut server = imap::replies::uid_search(&mut link.c.session, "ALL").await?;
        let mut cached = store.uids(fid)?;
        cached.retain(|uid| !server.remove(uid));
        expunged = Some(cached);
        sorted(server)
    } else if mb.exists == 0 {
        vec![]
    } else if max_uid == 0 || rewindow {
        // Changed window can hold UIDs below the highest cached one. List window once.
        let q = match ctx.acct.sync.headers.since() {
            None => "ALL".to_string(),
            Some(ts) => format!("SINCE {}", imap_date(ts)),
        };
        requests += 1;
        let mut found = imap::replies::uid_search(&mut link.c.session, &q).await?;
        for uid in store.uids(fid)? { found.remove(&uid); }
        sorted(found)
    } else {
        requests += 1;
        sorted(imap::replies::uid_search(&mut link.c.session, &format!("UID {}:*", max_uid + 1)).await?)
            .into_iter()
            .filter(|u| *u > max_uid)
            .collect()
    };
    let total = new_uids.len();
    for (i, chunk) in new_uids.chunks(HEADER_CHUNK).enumerate() {
        requests += 1;
        let fetches = ctx.network.read(link.fetch_headers(name, chunk)).await?;
        let headers: Vec<Header> = fetches
            .iter()
            .filter_map(|f| {
                let received = f.internal_date();
                let mut h = store::parse_header(
                    f.uid?,
                    f.header().unwrap_or(b""),
                    received,
                    f.size.unwrap_or(0),
                    flags_of(f),
                );
                h.keywords = keywords_of(f);
                if let Some(bs) = f.bodystructure() {
                    h.attachments = attachments_in(bs);
                }
                Some(h)
            })
            .collect();
        store.insert_headers(fid, &headers)?;
        changed = true;
        if total > HEADER_CHUNK {
            ctx.folder_status(name, format!("headers {}/{total}", (i * HEADER_CHUNK + chunk.len())));
            ctx.send(Event::Changed(fid));
        }
    }

    if fresh {
        // Wait for all headers before relinking cached files so an interrupted pass cannot
        // misclassify them as stale.
        let n = store.relink(fid)?;
        // New rows may already have local edits. Bind them to the selected
        // generation before pushing, without advancing the sync cursor.
        if uidvalidity != 0 { store.set_folder_state(fid, st)?; }
        if n > 0 {
            ctx.folder_status(name, format!("relinked {n} Maildir files using current server flags"));
        }
    }

    // Merge local and remote flag edits against their last shared state.
    let mut server_flags = Vec::new();
    let mut server_keywords = Vec::new();
    if let Some((_, flags)) = &delta {
        for (uid, raw) in flags {
            let iter = raw.iter().map(|s| Flag::from(s.as_str()));
            server_flags.push((*uid, flag_bits(iter.clone())));
            server_keywords.push((*uid, keywords(iter)));
        }
    } else if max_uid > 0 && !unchanged {
        let query = if link.c.condstore && st.highestmodseq > 0 && seq >= st.highestmodseq {
            (mb.highest_modseq != Some(st.highestmodseq))
                .then(|| ("1:*".to_string(), format!("(UID FLAGS) (CHANGEDSINCE {})", st.highestmodseq)))
        } else if full {
            Some(("1:*".to_string(), "(UID FLAGS)".to_string()))
        } else {
            Some((format!("{}:*", max_uid.saturating_sub(RECENT_FLAG_WINDOW).max(1)), "(UID FLAGS)".to_string()))
        };
        if let Some((set, q)) = query {
            requests += 1;
            let fetches = link.uid_fetch(&set, &q).await?;
            server_flags = fetches.iter().filter_map(|f| Some((f.uid?, flags_of(f)))).collect();
            server_keywords = fetches.iter().filter_map(|f| Some((f.uid?, keywords_of(f)))).collect();
        }
    }
    let kw_pushes = store.merge_keywords(fid, &server_keywords, IdentityKind::Imap, |k| ctx.acct.validate_keyword(k).is_ok())?;
    changed |= !kw_pushes.is_empty();
    let pushes = store.merge_flags(fid, &server_flags, IdentityKind::Imap)?;
    if !server_flags.is_empty() {
        store.flush()?;
    }
    changed |= !server_flags.is_empty() || !pushes.is_empty();
    push(link, store, pushes, kw_pushes).await?;

    // Check for expunges when the server count disagrees with the index.
    let expected = st.server_exists as usize + total;
    if !stable_membership && max_uid > 0 && (expunged.is_some() || mb.exists as usize != expected || full) {
        let gone = if let Some(gone) = expunged {
            gone
        } else {
            requests += 1;
            let server = imap::replies::uid_search(&mut link.c.session, "ALL").await?;
            store.uids(fid)?.into_iter().filter(|u| !server.contains(u)).collect()
        };
        if !gone.is_empty() {
            store.delete_uids(fid, &gone)?;
            changed = true;
        }
    }

    let complete = all && (stable_membership || inventory || max_uid == 0 || delta.is_some())
        && next > 0 && seq > 0 && uidvalidity > 0 && store.indexed_count(fid)? == mb.exists as usize;
    let snapshot = complete.then(|| format!("{uidvalidity}:{seq}:{}:{next}", mb.exists));
    st.server_exists = mb.exists;
    st.highestmodseq = seq;
    store.transaction(|s| {
        if snapshot != saved { s.set_state(account, &marker, snapshot.as_deref())?; }
        if rewindow { s.set_state(account, &window_key, Some(&window))?; }
        s.set_folder_state(fid, st)?;
        if let Some(id) = &mb.mailbox_id { s.set_imap_mailbox_id(fid, id)?; }
        Ok(())
    })?;
    if changed {
        ctx.send(Event::Changed(fid));
    }
    thurn_net::sync_stats::record(account, "IMAP", requests, u64::from(stable_membership), 1, stable_membership || delta.is_some());
    Ok(())
}

fn vanished(store: &Store, fid: i64, ranges: &mut [std::ops::RangeInclusive<u32>]) -> Result<Vec<u32>> {
    if ranges.is_empty() { return Ok(vec![]); }
    for r in ranges.iter_mut() {
        if r.is_empty() { *r = *r.end()..=*r.start(); }
    }
    ranges.sort_unstable_by_key(|r| *r.start());
    let mut i = 0;
    let mut ids = store.uids(fid)?;
    ids.sort_unstable();
    ids.retain(|uid| {
        while i < ranges.len() && ranges[i].end() < uid { i += 1; }
        i < ranges.len() && ranges[i].contains(uid)
    });
    Ok(ids)
}

/// Fill one page of missing identifiers, newest first. Advance past UIDs that
/// disappeared during the request; the next folder reconciliation handles them.
async fn backfill_object_ids(link: &mut Link, store: &mut Store, fid: i64, name: &str, before: i64) -> Result<i64> {
    let uids = store.missing_imap_ids(fid, before, HEADER_CHUNK)?;
    let Some(&first) = uids.first() else { return Ok(0) };
    link.ensure_selected(name).await?;
    let Some((epoch, mailbox)) = &link.object_mailbox else { return Ok(0) };
    let ids = imap::object_ids::fetch(&mut link.c.session, &uids).await?;
    store.save_imap_ids(fid, *epoch, mailbox, ids.into_iter().map(|i| (i.uid, i.email, i.thread)))?;
    Ok(if uids.len() == HEADER_CHUNK { i64::from(first) } else { 0 })
}

type Downloaded = Vec<(u32, Vec<u8>, bool)>;

/// Validate both successful and missing replies under the same write lock.
pub(super) fn store_batch(paths: &Paths, mut requested: HashMap<u32, CapturedTarget>, bodies: Downloaded, upgrading: bool) -> Result<usize> {
    let store = Store::open(paths)?;
    let n = requested.len();
    store.transaction(|s| {
        for (uid, raw, partial) in bodies {
            if let Some(t) = requested.remove(&uid)
                && s.pending_body_attempts(t.id, t.folder, uid)?.is_some() {
                s.store_body_for(&t, &raw, partial)?;
            }
        }
        for (uid, t) in requested {
            if !s.still_current(&t)? || s.pending_body_attempts(t.id, t.folder, uid)?.is_none() { continue; }
            if upgrading { s.defer_body(t.folder, uid)?; }
            else { s.mark_body_unavailable(t.folder, &[uid])?; }
        }
        Ok(())
    })?;
    store.flush()?;
    Ok(n)
}

/// Decode a MIME parameter value: RFC 2231 (`name*` = charset''%xx) and
/// RFC 2047 encoded words.
fn decode_param(key: &str, value: &str) -> String {
    if key.ends_with('*') {
        let v = value.splitn(3, '\'').nth(2).unwrap_or(value);
        let mut bytes = Vec::with_capacity(v.len());
        let b = v.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len()
                && let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    bytes.push(x);
                    i += 3;
                    continue;
                }
            bytes.push(b[i]);
            i += 1;
        }
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    if value.contains("=?") {
        let fake = format!("Subject: {value}\r\n\r\n");
        if let Some(s) = mail_parser::MessageParser::default().parse_headers(fake.as_bytes()).and_then(|m| m.subject().map(str::to_string)) {
            return s;
        }
    }
    value.to_string()
}

/// Attachments named in a BODYSTRUCTURE: leaves marked as attachments or
/// carrying a file name (text shown inline doesn't count).
fn attachments_in(b: &async_imap::imap_proto::BodyStructure<'_>) -> Vec<store::AttInfo> {
    use async_imap::imap_proto::BodyStructure as B;
    let mut out = vec![];
    let mut stack = vec![b];
    while let Some(b) = stack.pop() {
        match b {
            B::Multipart { bodies, .. } => stack.extend(bodies.iter().rev()),
            B::Basic { common, other, .. } | B::Text { common, other, .. } | B::Message { common, other, .. } => {
                let params = |p: &Option<Vec<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)>>, want: &str| {
                    p.iter().flatten().find_map(|(k, v)| {
                        let k = k.to_ascii_lowercase();
                        (k == want || k == format!("{want}*")).then(|| decode_param(&k, v))
                    })
                };
                let name = common
                    .disposition
                    .as_ref()
                    .and_then(|d| params(&d.params, "filename"))
                    .or_else(|| params(&common.ty.params, "name"));
                let attachment = common.disposition.as_ref().is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let ty = format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase();
                let inline_text = matches!(ty.as_str(), "text/plain" | "text/html") && !attachment;
                if (attachment || name.is_some()) && !inline_text {
                    out.push(store::AttInfo {
                        name: crate::attachments::safe_name(name.as_deref().unwrap_or("")),
                        content_type: ty,
                        size: other.octets as u64,
                    });
                }
            }
        }
    }
    out
}

pub(super) fn to_node(b: &async_imap::imap_proto::BodyStructure<'_>) -> crate::partial::Node {
    use async_imap::imap_proto::BodyStructure as B;
    use crate::partial::Node;
    match b {
        B::Multipart { common, bodies, .. } => Node::Multipart {
            boundary: common
                .ty
                .params
                .iter()
                .flatten()
                .find(|(k, _)| k.eq_ignore_ascii_case("boundary"))
                .map(|(_, v)| v.to_string())
                .unwrap_or_default(),
            children: bodies.iter().map(to_node).collect(),
        },
        B::Basic { common, other, .. } | B::Text { common, other, .. } | B::Message { common, other, .. } => Node::Leaf {
            content_type: format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase(),
            attachment: common.disposition.as_ref().is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment")),
            size: other.octets as u64,
        },
    }
}

/// Download messages, leaving attachments over `limit` bytes on the server
/// (replaced by markers; see `partial`). Messages with nothing to leave out
/// are fetched whole.
async fn fetch_without_attachments(link: &mut Link, batch: &[u32], limit: u64, allowed: u64) -> Result<Downloaded> {
    use async_imap::imap_proto::{MessageSection, SectionPath};
    let (structures, unreadable) = link.fetch_structures(batch).await?;
    // Recover unreadable BODYSTRUCTURE responses by fetching the complete message.
    let mut whole = unreadable;
    let mut partial = vec![];
    for (uid, node) in structures {
        match crate::partial::plan(&node, limit) {
            Some(omit) => partial.push((uid, node, omit)),
            None => whole.push(uid),
        }
    }
    let mut out: Downloaded = vec![];
    if !whole.is_empty() {
        whole.sort_unstable();
        let fetches = link.uid_fetch_limited(&uid_set(&whole), "(UID BODY.PEEK[])", allowed).await?;
        out.extend(fetches.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))));
    }
    for (uid, node, omit) in partial {
        let sections = crate::partial::sections(&node, &omit);
        let items: Vec<String> = std::iter::once("UID".to_string())
            .chain(std::iter::once("BODY.PEEK[HEADER]".to_string()))
            .chain(sections.iter().map(|(p, mime)| {
                format!("BODY.PEEK[{}{}]", crate::partial::section(p), if *mime { ".MIME" } else { "" })
            }))
            .collect();
        let fetches = link.uid_fetch(&uid.to_string(), &format!("({})", items.join(" "))).await?;
        let Some(f) = fetches.iter().find(|f| f.uid == Some(uid)) else { continue };
        let Some(header) = f.header() else { continue };
        let message_id = mail_parser::MessageParser::default()
            .parse_headers(header)
            .and_then(|m| m.message_id().map(str::to_string))
            .unwrap_or_else(|| format!("uid {uid}"));
        let mime = |p: &[u32]| f.section(&SectionPath::Part(p.to_vec(), Some(MessageSection::Mime))).map(<[u8]>::to_vec);
        let body = |p: &[u32]| f.section(&SectionPath::Part(p.to_vec(), None)).map(<[u8]>::to_vec);
        match crate::partial::assemble(header, &node, &omit, &message_id, &mime, &body) {
            Some(raw) => out.push((uid, raw, true)),
            None => {
                // Fetch the complete message when the sections disagree with BODYSTRUCTURE.
                let full = link.uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])").await?;
                out.extend(full.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))));
            }
        }
    }
    Ok(out)
}

async fn download(ctx: &Ctx, link: &mut Link, uids: &[u32], allowed: u64) -> Result<Downloaded> {
    match ctx.acct.sync.attachments {
        crate::config::Attachments::All => {
            let fetches = ctx.network.read(link.uid_fetch_limited(&uid_set(uids), "(UID BODY.PEEK[])", allowed)).await?;
            Ok(fetches.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))).collect())
        }
        crate::config::Attachments::UpTo(limit) => ctx.network.read(fetch_without_attachments(link, uids, limit, allowed)).await,
    }
}

type Writer = tokio::task::JoinHandle<Result<usize>>;

/// Overlap downloading the next batch with storing the previous one. Limit work per call so push
/// notifications can interrupt backfill.
pub(super) async fn fetch_bodies(ctx: &Ctx, link: &mut Link, store: &mut Store, fid: i64, name: &str, progress: &mut OfflineProgress) -> Result<usize> {
    let policy = &ctx.acct.sync;
    let limit = BODY_BATCH_MAX * BODY_BATCHES_PER_CALL;
    let mut missing = store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, limit, false)?.into_iter().map(|(uid, _, size)| (uid, size)).collect::<Vec<_>>();
    let upgrading = missing.is_empty() && policy.attachments == crate::config::Attachments::All;
    if upgrading {
        missing.extend(store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, limit, true)?
            .into_iter().map(|(uid, _, size)| (uid, size)));
    }
    if missing.is_empty() {
        return Ok(0);
    }
    progress.begin(ctx, store, fid, name, missing.len(), limit)?;
    let mut batches: Vec<(Vec<u32>, u64)> = vec![];
    for (uid, size) in missing {
        let start_new = match batches.last() {
            None => true,
            Some((b, bytes)) => b.len() >= BODY_BATCH_MAX || bytes + size as u64 > BODY_BATCH_BYTES,
        };
        if start_new {
            batches.push((vec![], 0));
        }
        let (b, bytes) = batches.last_mut().unwrap();
        b.push(uid);
        *bytes += size as u64;
    }
    let mut writer: Option<Writer> = None;
    let mut handled = 0;
    for (mut batch, claimed) in batches {
        batch.sort_unstable();
        // Allow for servers whose listed sizes run somewhat short.
        let allowed = claimed.saturating_mul(2).saturating_add(BATCH_SLACK);
        let mut requested = store.capture_uids(fid, &batch, IdentityKind::Imap)?;
        let Some(first) = requested.values().next() else { continue };
        link.check_epoch(name, first.epoch()?).await?;
        let bodies = match download(ctx, link, &batch, allowed).await {
            Err(e) if imap::replies::refused(&e) => {
                // Refusal is no proof message is gone. Ask one by one, count failed try only for refused ones.
                log::warn!(account = ctx.acct.name.as_str(), folder = name, imap_error = brief(&e); "Server refused {} messages, asking one by one", batch.len());
                let mut got = vec![];
                for &uid in &batch {
                    match download(ctx, link, &[uid], allowed).await {
                        Ok(body) => got.extend(body),
                        Err(e) if imap::replies::refused(&e) => {
                            if let Some(t) = requested.remove(&uid) { super::body_batch::record_failure(store, &t)?; }
                        }
                        Err(e) => return Err(e),
                    }
                }
                got
            }
            other => other?,
        };
        if let Some(h) = writer.take() {
            progress.advance(ctx, name, h.await??);
            ctx.send(Event::Changed(fid));
        }
        ctx.downloaded(bodies.len(), bodies.iter().map(|(_, raw, _)| raw.len()).sum());
        handled += batch.len();
        let paths = ctx.paths.clone();
        writer = Some(tokio::task::spawn_blocking(move || store_batch(&paths, requested, bodies, upgrading)));
    }
    if let Some(h) = writer {
        progress.advance(ctx, name, h.await??);
    }
    ctx.send(Event::Changed(fid));
    Ok(handled)
}
