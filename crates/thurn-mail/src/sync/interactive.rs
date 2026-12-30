use super::*;

pub(crate) async fn interactive<R: IndexedRemote>(ctx: Ctx, mut rx: UnboundedReceiver<Cmd>, kick: UnboundedSender<Kick>, mut remote: Option<R>) {
    let mut store = match Store::open(&ctx.paths) {
        Ok(s) => s,
        Err(e) => return ctx.error(e),
    };
    let mut connection = ctx.network.subscribe();
    let mut last_use = Instant::now();
    while let Some(cmd) = rx.recv().await {
        if let Cmd::BatchEnd(done) = cmd { let _ = done.send(()); continue; }
        if connection.has_changed().unwrap_or(false) {
            remote = None;
            connection.borrow_and_update();
        }
        // Server or NAT drops quiet IMAP connection without notice, and move is not safe to repeat.
        if R::KIND == IdentityKind::Imap && last_use.elapsed() > STALE_AFTER { remote = None; }
        if ctx.offline_command(&store, &cmd) { continue; }
        let r = match cmd {
            Cmd::Transmit(built) => crate::send::transmit(&ctx.acct, &ctx.paths, &built)
                .await
                .map(|_| ctx.status(format!("redirected to {}", built.recipients.join(", "))))
                .map_err(|e| e.context("not sent")),
            Cmd::Compose { draft, action, reply } => {
                finish_compose(&ctx, &mut store, *draft, action, reply, &kick).await;
                Ok(())
            }
            Cmd::ServerSearch { generation, words } => {
                ctx.status("searching the server…");
                match super::search::search(&ctx.acct, &ctx.paths, &words).await {
                    Ok(ids) => {
                        ctx.status(format!("server: {} matches", ids.len()));
                        ctx.send(Event::Found { generation, ids });
                        Ok(())
                    }
                    Err(e) => Err(e.context("server search")),
                }
            }
            Cmd::Act { id, source, target } => {
                let fid = store.folder_of(id).ok().flatten();
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    anyhow::ensure!(store.folder_of(id)? == Some(source), "Message changed folders before move");
                    crate::actions::apply(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, id, &target, true).await
                }
                .await;
                if let Some(f) = fid {
                    ctx.send(Event::Changed(f));
                }
                r.map(|msg| {
                    let _ = kick.send(Kick::All);
                    ctx.status_detail("Message action completed", msg)
                })
            }
            Cmd::Folder(op) => {
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    crate::actions::folder_op(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, &op).await
                }
                .await;
                ctx.send(Event::Folders);
                let _ = kick.send(Kick::All);
                r.map(|msg| ctx.status_detail("Folder action completed", msg))
            }
            cmd => {
                let (mut cmd, saved) = cmd.split_receipt();
                let operation = match &cmd {
                    Cmd::FetchBody(_) | Cmd::Preview(..) => "download message",
                    Cmd::Complete(_) => "download complete message",
                    Cmd::SetFlag { .. } => "update message flag",
                    Cmd::SetKeyword { .. } => "update message keyword",
                    _ => unreachable!(),
                };
                let result = async {
                    let Some(t) = prepare::<R>(&ctx, &store, &mut cmd)? else { return Ok(()) };
                    if let Some(saved) = saved { let _ = saved.send(()); }
                    let first = handle(&ctx, &mut store, &mut remote, &mut cmd, &t).await;
                    if let Err(e) = &first && R::KIND == IdentityKind::Imap
                        && !network::interrupted(e) && !e.is::<FolderChanged>()
                    {
                        remote = None;
                        return handle(&ctx, &mut store, &mut remote, &mut cmd, &t).await;
                    }
                    if let Err(e) = &first && R::KIND == IdentityKind::Remote && retry::unauthorized(e)
                        && let Some(session) = remote.take()
                    {
                        ctx.network.check()?;
                        if matches!(ctx.acct.auth, crate::config::Auth::Oauth2 { .. }) {
                            crate::oauth::access_token_except(&ctx.acct, &ctx.paths, session.bearer()).await?;
                        }
                        return handle(&ctx, &mut store, &mut remote, &mut cmd, &t).await.map_err(crate::jmap::sign_in_error);
                    }
                    first
                }.await.with_context(|| format!("{}: {operation}", match R::KIND { IdentityKind::Graph => "Graph", IdentityKind::Remote => "JMAP", IdentityKind::Imap => "IMAP" }));
                match result {
                    Err(error) if network::interrupted(&error) => {
                        remote = None;
                        ctx.sync_failure(&error, false, 0);
                        Ok(())
                    }
                    result => result,
                }
            }
        };
        if let Err(e) = r {
            if let Some(FolderChanged(name)) = e.downcast_ref() { let _ = kick.send(Kick::Folder(name.clone())); }
            remote = None;
            ctx.error_detail("Interactive command failed", format!("{e:#}"));
        }
        last_use = Instant::now();
    }
}

const STALE_AFTER: Duration = Duration::from_secs(240);

pub(crate) async fn finish_compose(
    ctx: &Ctx,
    store: &mut Store,
    draft: crate::compose::Draft,
    action: crate::send::ComposeAction,
    reply: mpsc::Sender<Result<String, String>>,
    kick: &UnboundedSender<Kick>,
) {
    let result = crate::send::finish(&ctx.acct, &ctx.paths, store, draft, action).await.map_err(|e| format!("{e:#}"));
    match &result {
        Ok(message) => ctx.status_detail("Compose action completed", message),
        Err(error) => ctx.error(error),
    }
    let _ = reply.send(result);
    let _ = kick.send(Kick::All);
    ctx.send(Event::Folders);
}

fn body_ready(ctx: &Ctx, cmd: &mut Cmd, id: i64) {
    ctx.send(Event::Body(id));
    if let Cmd::Preview(_, reply) = cmd && let Some(tx) = reply.take() {
        let _ = tx.send(());
    }
}

pub(crate) fn prepare<R: Remote>(ctx: &Ctx, store: &Store, cmd: &mut Cmd) -> Result<Option<CapturedTarget>> {
    let id = match cmd {
        Cmd::FetchBody(id) | Cmd::Preview(id, _) | Cmd::Complete(id) | Cmd::SetFlag { id, .. } | Cmd::SetKeyword { id, .. } => *id,
        _ => return Ok(None),
    };
    if matches!(cmd, Cmd::FetchBody(_) | Cmd::Preview(..)) && store.load_body(id)?.is_some() {
        body_ready(ctx, cmd, id);
        return Ok(None);
    }
    let Some(t) = store.capture(id, R::KIND)? else { return Ok(None) };
    match cmd {
        Cmd::SetFlag { flag, on, .. } => store.set_flag(id, *flag, *on)?,
        Cmd::SetKeyword { keyword, on, .. } => {
            if *on { ctx.acct.validate_keyword(keyword)?; }
            store.set_keyword(id, keyword, *on)?;
        }
        _ => return Ok(Some(t)),
    }
    ctx.send(Event::Changed(t.folder));
    Ok(Some(t))
}

pub(crate) async fn handle<R: IndexedRemote>(ctx: &Ctx, store: &mut Store, link: &mut Option<R>, cmd: &mut Cmd, t: &CapturedTarget) -> Result<()> {
    if !ctx.network.online() || t.uid == 0 { return Ok(()); }
    if link.is_none() { *link = Some(R::connect(&ctx.acct, &ctx.paths).await?); }
    let remote = link.as_mut().unwrap();
    let delta = match &*cmd {
        Cmd::FetchBody(_) | Cmd::Preview(..) | Cmd::Complete(_) => {
            let raw = ctx.network.read(remote.fetch_message(t)).await?;
            if store.store_body_for(t, &raw, false)? {
                store.flush()?;
                body_ready(ctx, cmd, t.id);
            } else { log::debug!("Discarded a stale message download"); }
            return Ok(());
        }
        Cmd::SetFlag { flag, on, .. } => {
            if R::KIND == IdentityKind::Graph && flag & (store::ANSWERED | store::FORWARDED) != 0 {
                let Some(row) = store.row(t.id)? else { return Ok(()) };
                crate::graph_inbox::verb_delta(row.flags)
            } else if *on { EditDelta::Flags(*flag, 0) } else { EditDelta::Flags(0, *flag) }
        }
        Cmd::SetKeyword { keyword, on, .. } => {
            if *on { EditDelta::Keywords(vec![keyword.clone()], vec![]) }
            else { EditDelta::Keywords(vec![], vec![keyword.clone()]) }
        }
        _ => return Ok(()),
    };
    remote.edit(store, std::slice::from_ref(t), &delta).await
}
