//! A reconnect never replays interactive writes. Only push reads may be
//! abandoned by this loop. Mail workers check connectivity at safe boundaries.
use super::*;
use tokio::sync::watch;

trait Worker {
    async fn run(&mut self, attempt: &mut u32, connection: &mut watch::Receiver<bool>) -> Option<Duration>;

    /// A queued request that may cut a wait short. False when its channel closes.
    async fn requested(&mut self) -> bool { std::future::pending().await }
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
            // The first pass after reconnecting covers this request.
            open = worker.requested() => if open { continue } else { return },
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
            open = worker.requested() => if !open { return },
        }
    }
}

struct Mail<'a> { ctx: &'a Ctx, kicks: UnboundedReceiver<Kick>, once: bool, graph: crate::graph_inbox::Progress }

impl Worker for Mail<'_> {
    async fn run(&mut self, attempt: &mut u32, connection: &mut watch::Receiver<bool>) -> Option<Duration> {
        let ctx = self.ctx;
        let run = if ctx.acct.receives_graph() {
            crate::graph_inbox::run_syncer(ctx, &mut self.kicks, self.once, attempt, connection, &mut self.graph).await
        } else if ctx.acct.is_jmap() {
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

    async fn requested(&mut self) -> bool {
        if !self.ctx.acct.receives_graph() { return std::future::pending().await; }
        crate::graph_inbox::wait_for_retry(&mut self.kicks).await
    }
}

pub(super) async fn syncer(ctx: Ctx, kicks: UnboundedReceiver<Kick>, once: bool, check: watch::Receiver<()>) {
    supervise(&ctx.network, Mail { ctx: &ctx, kicks, once, graph: crate::graph_inbox::Progress::new() }, Wake::Manual(check)).await;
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

    // Every pass fails before any network use: a file replaces the lock directory.
    fn graph() -> (tempfile::TempDir, Ctx, mpsc::Receiver<Event>) {
        let (dir, mut ctx, _, _, _, events) = maildir_tests::fixture();
        ctx.acct.imap = None;
        ctx.acct.graph = Some(toml::from_str("receive = true").unwrap());
        std::fs::write(ctx.paths.data_dir.join("graph-mail-sync"), "").unwrap();
        (dir, ctx, events)
    }

    async fn passes(events: &mpsc::Receiver<Event>, after: Duration) -> usize {
        sleep(after).await;
        events.try_iter().filter(|e| matches!(e, Event::Error(_))).count()
    }

    #[tokio::test(start_paused = true)]
    async fn graph_waits_end_on_requests_and_network_changes() {
        const SOON: Duration = Duration::from_secs(1);
        let (_dir, ctx, events) = graph();
        let network = ctx.network.clone();
        let (kick, kicks) = unbounded_channel();
        let (check, signal) = watch::channel(());
        let task = tokio::spawn(syncer(ctx, kicks, false, signal));
        assert_eq!(passes(&events, SOON).await, 1);
        assert_eq!(passes(&events, backoff(0)).await, 1);
        // Attempt 1 waits 30 seconds. A local change leaves that wait alone.
        kick.send(Kick::Local).unwrap();
        assert_eq!(passes(&events, SOON).await, 0);
        check.send(()).unwrap();
        assert_eq!(passes(&events, SOON).await, 1);
        kick.send(Kick::Folder("INBOX".into())).unwrap();
        assert_eq!(passes(&events, SOON).await, 1);
        // `check_now` sends both. One pass answers them.
        kick.send(Kick::All).unwrap();
        check.send(()).unwrap();
        assert_eq!(passes(&events, SOON).await, 1);

        network.set_online(false);
        assert_eq!(passes(&events, SOON).await, 0);
        kick.send(Kick::All).unwrap();
        check.send(()).unwrap();
        assert_eq!(passes(&events, backoff(9)).await, 0);
        network.set_online(true);
        assert_eq!(passes(&events, SOON).await, 1);
        // The attempt count restarted.
        assert_eq!(passes(&events, backoff(0)).await, 1);
        drop(kick);
        tokio::time::timeout(SOON, task).await.unwrap().unwrap();
        drop(check);
    }

    #[tokio::test(start_paused = true)]
    async fn offline_graph_exits_when_kicks_close() {
        let (_dir, ctx, _events) = graph();
        ctx.network.set_online(false);
        let (_check, signal) = watch::channel(());
        let (_, kicks) = unbounded_channel();
        tokio::time::timeout(Duration::from_secs(1), syncer(ctx, kicks, false, signal)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn graph_once_reports_one_failure_and_one_done() {
        let (_dir, ctx, events) = graph();
        let (_check, signal) = watch::channel(());
        let (_kick, kicks) = unbounded_channel();
        tokio::time::timeout(Duration::from_secs(1), syncer(ctx, kicks, true, signal)).await.unwrap();
        let events: Vec<_> = events.try_iter().collect();
        assert!(matches!(&events[..], [Event::Error(_), Event::Done(_)]), "{events:?}");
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
