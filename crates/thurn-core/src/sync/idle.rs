use super::*;

#[cfg(test)]
tokio::task_local! { pub(super) static PAUSE_ON_IDLE: (); }

/// Returns Ok(false) if the server can't IDLE at all.
pub(super) async fn run_idle(ctx: &Ctx, folder: &str, kick: &UnboundedSender<Kick>, attempt: &mut u32) -> Result<bool> {
    let c = imap::connect(&ctx.acct, &ctx.paths).await?;
    if !c.idle {
        return Ok(false);
    }
    let mut session = c.session;
    session.select(folder).await?;
    *attempt = 0;
    loop {
        let mut h = session.idle();
        h.init().await?;
        // Only the deadline test freezes time, after the continuation has arrived.
        #[cfg(test)]
        let _ = PAUSE_ON_IDLE.try_with(|_| tokio::time::pause());
        let res = {
            let (fut, stop) = h.wait_with_timeout(Duration::from_secs(25 * 60));
            let r = imap::activity::QUIET_IDLE.scope((), fut).await;
            drop(stop);
            r?
        };
        session = h.done().await?;
        if let IdleResponse::NewData(_) = res
            && kick.send(Kick::Folder(folder.to_string())).is_err() {
                return Ok(true);
            }
    }
}
