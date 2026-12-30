use super::*;

/// Batch equal edits without looking up a reused UID after the merge.
pub(crate) async fn push<R: Remote>(remote: &mut R, store: &mut Store,
    flags: Vec<(CapturedTarget, u8, u8)>, tags: Vec<store::KeywordEdit>) -> Result<()> {
    let mut groups: HashMap<EditDelta, Vec<CapturedTarget>> = HashMap::new();
    for (t, add, rem) in flags {
        groups.entry(EditDelta::Flags(add, rem)).or_default().push(t);
    }
    for (t, add, rem) in tags {
        groups.entry(EditDelta::Keywords(add, rem)).or_default().push(t);
    }
    for (delta, mut targets) in groups {
        targets.sort_unstable_by_key(|t| t.uid);
        remote.edit(store, &targets, &delta).await?;
    }
    Ok(())
}

/// Server answered and refused this one message. Connection and sign-in are fine.
fn refused(e: &anyhow::Error) -> bool {
    use async_imap::error::Error as ImapError;
    matches!(e.downcast_ref::<ImapError>(), Some(ImapError::No(_) | ImapError::Bad(_)))
        || matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Set(_)))
        || e.downcast_ref::<reqwest::StatusCode>().is_some_and(|s| s.is_client_error() && !matches!(s.as_u16(), 401 | 403 | 408 | 429))
}

/// True when message stays as is: change held, or refused by server. Refusal repeats
/// on every pass, so it must not stop the rest of the account. Other errors end the pass.
fn kept(ctx: &Ctx, result: Result<()>) -> Result<bool> {
    match moves::held(ctx, result) {
        Err(e) if refused(&e) => {
            log::warn!(account = ctx.acct.name.as_str(), detail = brief(&e); "Server refused a local change. Skipped, tried again next pass.");
            Ok(true)
        }
        other => other,
    }
}

/// Tell the server what other clients did in the Maildir: deletions, moves,
/// new files. Returns folders that need a flag push / resync.
pub(crate) async fn push_local<R: Remote>(ctx: &Ctx, remote: &mut R, store: &mut Store) -> Result<Vec<i64>> {
    let locks = ctx.paths.data_dir.join("maildir-sync");
    crate::platform::permissions::private_dir().recursive(true).create(&locks)?;
    let Some(_lock) = crate::store::lock_account(&locks, &ctx.acct.name)? else { return Ok(Vec::new()); };
    if let Err(e) = store.prune_changes(50_000) {
        log::warn!("Could not prune the message change log: {e:#}");
    }
    let changes = store.scan(&ctx.acct.name)?;
    for w in &changes.warnings {
        ctx.error_detail("Maildir scan warning", w);
    }
    let mut touched = changes.flagged.clone();
    let trash = store
        .folders()?
        .into_iter()
        .find(|f| f.account == ctx.acct.name && f.special.as_deref() == Some("trash"))
        .map(|f| f.name);
    let mut valid = HashMap::new();
    for (fid, name, _, _) in &changes.deleted {
        valid.insert(*fid, name);
    }
    for (fid, name, _, _) in &changes.moved {
        valid.insert(*fid, name);
    }
    let mut reset = std::collections::HashSet::new();
    for (fid, name) in valid {
        if !remote.matches_uidvalidity(name, store.folder_state(fid)?.uidvalidity).await? {
            reset.insert(fid);
            touched.push(fid);
        }
    }
    let mut held = 0;
    let mut applied = 0;
    for (fid, name, uid, id) in &changes.deleted {
        ctx.network.check()?;
        if reset.contains(fid) { continue; }
        let Some(t) = store.capture(*id, R::KIND)? else { continue };
        if (t.folder, t.uid) != (*fid, *uid) { continue; }
        let result = match ctx.acct.sync.local_delete {
            LocalDelete::Ignore => {
                store.detach(*fid, *uid)?;
                continue;
            }
            LocalDelete::Trash if trash.is_none() => {
                held += 1;
                continue;
            }
            LocalDelete::Trash if trash.as_deref() != Some(name) => remote.move_msg(&t, trash.as_deref().unwrap(), false).await,
            _ => remote.delete_msg(&t).await,
        };
        if kept(ctx, result)? { continue; }
        store.transaction(|s| if s.still_current(&t)? { s.forget(*fid, *uid) } else { Ok(()) })?;
        touched.push(*fid);
        applied += 1;
    }
    for (fid, _, uid, to) in &changes.moved {
        if reset.contains(fid) { continue; }
        ctx.network.check()?;
        let Some(source) = store.move_source(*fid, *uid, to)? else { continue };
        let Some(t) = store.capture(source, R::KIND)? else { continue };
        if (t.folder, t.uid) != (*fid, *uid) || kept(ctx, remote.move_msg(&t, to, false).await)? { continue; }
        store.finish_move(source)?;
        applied += 1;
        touched.extend(store.folder_named(&ctx.acct.name, to)?);
        touched.push(*fid);
    }
    for up in store.uploads(&ctx.acct.name)? {
        let raw = match tokio::fs::read(&up.path).await {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => { ctx.error_detail("Cannot read local mail", format!("Cannot read {}: {e}", up.path.display())); continue; }
        };
        if crate::partial::has_placeholder(&raw) {
            store.hold_upload(up.id)?;
            ctx.error_detail("Upload held for incomplete attachments", format!("{} contains undownloaded attachments. Upload held.", up.path.display()));
            continue;
        }
        if ctx.acct.receives_graph() && up.flags & crate::store::DRAFT == 0
            && store.special_folder(&ctx.acct.name, "drafts")?.is_none_or(|(_, n)| n != up.folder)
        {
            store.hold_upload(up.id)?;
            ctx.error_detail("Graph upload kept locally", format!("{} kept locally. Microsoft Graph can upload MIME as a draft only.", up.path.display()));
            continue;
        }
        ctx.network.check()?;
        if let Err(e) = remote.append(&up.folder, &raw, up.flags, up.date).await {
            // A disconnected account should retry with backoff. Only a rejection
            // of this APPEND or Email/import counts against the file.
            use async_imap::error::Error as ImapError;
            let rejected = matches!(e.downcast_ref::<ImapError>(), Some(ImapError::No(_) | ImapError::Bad(_) | ImapError::Validate(_) | ImapError::Append))
                || matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Set(_)))
                || matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Problem(p)) if p.status() == Some(413));
            if !rejected { return Err(e); }
            if store.upload_failed(up.id)? == 3 {
                ctx.error_detail("Upload held after three failures", format!("Upload held after three failures for {}: {e}", up.path.display()));
            } else {
                log::warn!(account = ctx.acct.name.as_str(), path:% = up.path.display(), detail:% = e; "Upload failed");
            }
            continue;
        }
        store.mark_uploaded(up.id)?;
        ctx.status_detail("Uploaded new local message", format!("uploaded new local message to {}", up.folder));
    }
    if held > 0 {
        ctx.error(format!("{held} local deletion(s) pending: configure the Trash folder in [account.folders]"));
    }
    if applied > 0 {
        ctx.status(format!("applied {applied} local changes from the Maildir"));
    }
    touched.sort_unstable();
    touched.dedup();
    Ok(touched)
}
