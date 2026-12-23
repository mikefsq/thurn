use super::*;

/// Apply verified changes to existing events when auto-apply is enabled. New invitations and
/// unverifiable sources remain queued for review. Return the actions taken.
pub async fn auto_apply(cfg: &Config, paths: &Paths) -> Result<Vec<String>> {
    if !cfg.calendar.auto_apply {
        return Ok(vec![]);
    }
    let store = Store::open(paths)?;
    let Some(_lock) = crate::store::lock_account(&paths.data_dir, "invitation-auto-apply")? else { return Ok(vec![]) };
    let mut files = Vec::new();
    match std::fs::read_dir(paths.invites()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                files.push((modified, entry.file_name().to_string_lossy().into_owned(), entry.path()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let done = store.applied()?;
    if !done.contains("") {
        store.transaction(|s| {
            for (_, name, _) in &files { s.finish_invitation(name, "baseline", "")?; }
            s.finish_invitation("", "baseline", "")
        })?;
        return Ok(vec![]);
    }
    files.sort();
    let mut out = Vec::new();
    for (_, name, path) in files {
        if done.contains(&name) { continue; }
        let queued = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => { store.invitation_failure(&name, &format!("Cannot read invitation: {e}"))?; continue; }
        };
        let Some(mut inv) = parse(&String::from_utf8_lossy(&queued)) else {
            store.finish_invitation(&name, "manual", "Invalid invitation")?;
            continue;
        };
        let source = match verify_source(cfg, &store, &name, &queued) {
            Ok(source) => source,
            Err(SourceError::Manual(why)) => {
                store.finish_invitation(&name, "manual", &why)?;
                continue;
            }
            Err(SourceError::Retry(why)) => {
                store.invitation_failure(&name, &why)?;
                continue;
            }
        };
        inv.receiving_account = source.account.clone();
        inv.sender = Some(source.sender.clone());
        match apply_one(cfg, paths, &inv, &name, &source).await {
            Ok(Some(m)) => {
                store.finish_invitation(&name, "applied", "")?;
                out.push(format!("{}: {m}", inv.summary));
            }
            Ok(None) => store.finish_invitation(&name, "manual", "No automatic action")?,
            Err(e) => store.invitation_failure(&name, &format!("{e:#}"))?,
        }
    }
    Ok(out)
}

/// Apply a verified organizer update, cancellation or attendee response to an existing event.
/// Verify provenance before looking up the target.
pub(super) async fn apply_one(cfg: &Config, paths: &Paths, inv: &Invite, file: &str, source: &Source) -> Result<Option<String>> {
    let store = Store::open(paths)?;
    let matches = existing(cfg, &store, &source.account, &inv.uid)?;
    let [(o, c)] = matches.as_slice() else { return Ok(None) };
    validate_events(inv, o)?;
    if c.is_local() || c.readonly || (crate::graph_calendar::is_graph(c) && crate::graph_calendar::exchange_meeting(o)) {
        return Ok(None);
    }
    let master = o.ical.master_or_first().context("no event")?;
    let Some((account, me)) = identity_in(cfg, master, &source.account) else { return Ok(None) };
    if account != source.account || !cfg.account(&account)?.is_me(&me.email) {
        return Ok(None);
    }
    let organizer = master.get("ORGANIZER").map(Person::of).map(|p| p.email).unwrap_or_default();
    if agreement(cfg, o, inv, source).is_err() { return Ok(None); }
    Ok(match inv.method.as_str() {
        "REPLY" if organizer.eq_ignore_ascii_case(&me.email) => {
            let done = apply_reply_as(cfg, paths, inv, &source.sender, o, c).await?;
            log_applied(paths, inv, &account, Some(file), &done);
            Some(done)
        }
        "CANCEL" if current_revision(inv, o, false)? => {
            let done = apply_cancel_as(cfg, paths, inv, o, c).await?;
            log_applied(paths, inv, &account, Some(file), &done);
            Some(done)
        }
        "REQUEST" if current_revision(inv, o, true)? => Some(accept_into_as(cfg, paths, inv, &account, &me, c, None, "", Save::Automatic(file, o)).await?),
        _ => None,
    })
}
