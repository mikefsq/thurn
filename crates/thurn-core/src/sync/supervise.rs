//! A reconnect never replays interactive writes. Only push reads may be
//! abandoned by this loop. Mail workers check connectivity at safe boundaries.
use super::*;
use tokio::sync::watch;

trait Worker {
    async fn run(&mut self, attempt: &mut u32, connection: &mut watch::Receiver<bool>) -> Option<Duration>;
}

enum Wake<'a> {
    Manual(watch::Receiver<()>),
    Push(&'a UnboundedSender<Kick>),
}

impl Wake<'_> {
    // A manual check is also queued as a kick, so it survives an offline wait.
    async fn manual_or_closed(&mut self) -> bool {
        match self {
            Self::Manual(check) => check.changed().await.is_ok(),
            Self::Push(kick) => { kick.closed().await; false }
        }
    }
}

async fn supervise(network: &Network, mut worker: impl Worker, mut wake: Wake<'_>) {
    let mut attempt = 0;
    loop {
        let mut connection = tokio::select! {
            biased;
            connection = network.connected() => connection,
            manual = wake.manual_or_closed() => if manual { continue } else { return },
        };
        let delay = match &mut wake {
            Wake::Manual(check) => {
                check.borrow_and_update();
                worker.run(&mut attempt, &mut connection).await
            }
            Wake::Push(kick) => {
                let mut changes = connection.clone();
                tokio::select! {
                    biased;
                    _ = changes.changed() => { attempt = 0; continue; }
                    _ = kick.closed() => return,
                    result = worker.run(&mut attempt, &mut connection) => result,
                }
            }
        };
        let Some(delay) = delay else { return };
        tokio::select! {
            biased;
            _ = connection.changed() => attempt = 0,
            manual = wake.manual_or_closed() => if !manual { return },
            _ = sleep(delay) => attempt = attempt.saturating_add(1),
        }
    }
}

struct Mail<'a> { ctx: &'a Ctx, kicks: UnboundedReceiver<Kick>, once: bool }

impl Worker for Mail<'_> {
    async fn run(&mut self, attempt: &mut u32, connection: &mut watch::Receiver<bool>) -> Option<Duration> {
        let ctx = self.ctx;
        let run = if ctx.acct.is_jmap() {
            crate::jmap::run_syncer(ctx, &mut self.kicks, self.once, attempt, connection).await
        } else {
            run_syncer(ctx, &mut self.kicks, self.once, attempt, connection).await
        };
        if let Err(e) = run {
            if e.is::<network::NetworkChanged>() || connection.has_changed().unwrap_or(false) {
                *attempt = 0;
                return Some(Duration::ZERO);
            }
            let delay = ctx.retrying(&e, self.once, *attempt);
            if !self.once { return Some(delay); }
        }
        ctx.send(Event::Done(ctx.acct.name.clone()));
        None
    }
}

pub(super) async fn syncer(ctx: Ctx, kicks: UnboundedReceiver<Kick>, once: bool, check: watch::Receiver<()>) {
    supervise(&ctx.network, Mail { ctx: &ctx, kicks, once }, Wake::Manual(check)).await;
}

struct Push<'a> {
    ctx: &'a Ctx,
    kick: &'a UnboundedSender<Kick>,
    folder: Option<String>,
    connected: bool,
}

impl Worker for Push<'_> {
    async fn run(&mut self, attempt: &mut u32, _: &mut watch::Receiver<bool>) -> Option<Duration> {
        if let Some(folder) = &self.folder {
            match run_idle(self.ctx, folder, self.kick, attempt).await {
                Ok(false) => {
                    self.ctx.status("server has no IDLE; relying on polling");
                    return None;
                }
                Ok(true) => return None,
                Err(e) if network::interrupted(&e) => {}
                Err(e) => self.ctx.status_detail("IMAP push interrupted", format!("push for {folder} interrupted: {e:#}")),
            }
            return Some(backoff(*attempt));
        }
        let result = crate::jmap::run_pusher(self.ctx, self.kick, attempt, &mut self.connected, crate::jmap::PUSH_IDLE).await;
        let delay = match result {
            Err(e) if !network::interrupted(&e) => {
                self.ctx.status_detail("JMAP push interrupted", format!("push interrupted: {e:#}"));
                backoff(*attempt)
            }
            _ => retry::push_delay(*attempt),
        };
        log::info!(account = self.ctx.acct.name.as_str(); "JMAP push disconnected, retrying in {}s", delay.as_secs());
        Some(delay)
    }
}

pub(crate) async fn push_worker(ctx: Ctx, kick: UnboundedSender<Kick>, folder: Option<String>) {
    supervise(&ctx.network, Push { ctx: &ctx, kick: &kick, folder, connected: false }, Wake::Push(&kick)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub(UnboundedSender<u32>);
    impl Worker for Stub {
        async fn run(&mut self, attempt: &mut u32, _: &mut watch::Receiver<bool>) -> Option<Duration> {
            self.0.send(*attempt).unwrap();
            Some(backoff(*attempt))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_is_interrupted_by_a_manual_check() {
        let (tx, mut rx) = unbounded_channel();
        let (check, signal) = watch::channel(());
        let start = Instant::now();
        let task = tokio::spawn(async move { supervise(&Network::new(true), Stub(tx), Wake::Manual(signal)).await });
        assert_eq!(rx.recv().await, Some(0));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(rx.is_empty());
        check.send(()).unwrap();
        assert_eq!(rx.recv().await, Some(0));
        assert!(start.elapsed() < backoff(0));
        drop(check);
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_resets_attempts_on_network_change() {
        let network = Network::new(true);
        let n = network.clone();
        let (tx, mut rx) = unbounded_channel();
        let (kick, receiver) = unbounded_channel();
        let task = tokio::spawn(async move { supervise(&n, Stub(tx), Wake::Push(&kick)).await });
        assert_eq!(rx.recv().await, Some(0));
        assert_eq!(rx.recv().await, Some(1));
        network.set_online(false);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(rx.is_empty());
        network.set_online(true);
        assert_eq!(rx.recv().await, Some(0));
        drop(receiver);
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn offline_workers_exit_when_channels_close() {
        let network = Network::new(false);
        let (kick, receiver) = unbounded_channel();
        let (manual, check) = watch::channel(());
        drop((receiver, manual));
        for wake in [Wake::Push(&kick), Wake::Manual(check)] {
            let (tx, mut rx) = unbounded_channel();
            tokio::time::timeout(Duration::from_secs(1), supervise(&network, Stub(tx), wake)).await.unwrap();
            assert_eq!(rx.recv().await, None);
        }
    }

    #[test]
    fn push_policies_keep_their_delays() {
        assert_eq!([0,1,9].map(|n| retry::push_delay(n).as_secs()), [2,4,300]);
        assert_eq!([0,1,9].map(|n| backoff(n).as_secs()), [15,30,480]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_mid_write_reconciles() {
        struct Write<'a>(&'a Network, &'a mut Vec<&'static str>);
        impl Worker for Write<'_> {
            async fn run(&mut self, _: &mut u32, connection: &mut watch::Receiver<bool>) -> Option<Duration> {
                if !self.1.is_empty() {
                    self.1.push("reconcile");
                    return None;
                }
                self.1.push("submit");
                self.0.set_online(false);
                tokio::task::yield_now().await;
                self.1.push("pending");
                self.0.set_online(true);
                assert!(connection.has_changed().unwrap());
                Some(backoff(0))
            }
        }
        let network = Network::new(true);
        let (_tx, rx) = watch::channel(());
        let mut calls = vec![];
        supervise(&network, Write(&network, &mut calls), Wake::Manual(rx)).await;
        assert_eq!(calls, ["submit", "pending", "reconcile"]);
    }
}
