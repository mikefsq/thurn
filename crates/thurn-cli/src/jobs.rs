//! Ordered background work shared by the terminal views.
use std::{collections::VecDeque, sync::mpsc};
use thurn_app::config::Config;
use thurn_base::Paths;

type Work = Box<dyn FnOnce(Config, Paths) -> anyhow::Result<String> + Send>;

/// Run screen actions in submission order and retain each result until the reader collects it.
pub(crate) struct Jobs {
    cfg: Config,
    paths: Paths,
    queue: VecDeque<Work>,
    running: Option<mpsc::Receiver<Result<String, String>>>,
}

impl Jobs {
    pub fn new(cfg: &Config, paths: &Paths) -> Self {
        Jobs { cfg: cfg.clone(), paths: paths.clone(), queue: VecDeque::new(), running: None }
    }

    pub fn config(&self) -> &Config { &self.cfg }

    /// Associate status text with the queued action.
    pub fn run(&mut self, what: &str, f: impl FnOnce(Config, Paths) -> anyhow::Result<String> + Send + 'static) -> String {
        let after = self.busy();
        self.queue.push_back(Box::new(f));
        self.next();
        if after { format!("{what}… (after the one running)") } else { format!("{what}…") }
    }

    fn next(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(f) = self.queue.pop_front() else { return };
        let (cfg, paths) = (self.cfg.clone(), self.paths.clone());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f(cfg, paths).map_err(|e| format!("{e:#}")));
        });
        self.running = Some(rx);
    }

    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty()
    }

    /// Return one status update for completed work and indicate whether any action failed.
    pub fn poll(&mut self) -> Option<(String, bool)> {
        let mut done: Vec<Result<String, String>> = vec![];
        while let Some(rx) = &self.running {
            let r = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => Err("a background action stopped without a result".into()),
            };
            done.push(r);
            self.running = None;
            self.next();
        }
        if done.is_empty() {
            return None;
        }
        let error = done.iter().any(|r| r.is_err());
        Some((done.into_iter().map(|r| r.unwrap_or_else(|e| e)).collect::<Vec<_>>().join("  ·  "), error))
    }
}

/// Continue after per-account failures and report changes alongside named errors.
pub(crate) fn sync_each<T>(items: impl IntoIterator<Item = T>, name: impl Fn(&T) -> String, mut sync: impl FnMut(&T) -> anyhow::Result<thurn_pim::SyncOutcome>) -> (thurn_pim::SyncOutcome, Vec<String>) {
    let (mut n, mut failed) = (thurn_pim::SyncOutcome::default(), vec![]);
    for it in items {
        match sync(&it) {
            Ok(k) => { n.changes += k.changes; n.pending_pages += k.pending_pages; }
            Err(e) => {
                let calendars = e.downcast_ref::<thurn_pim::calendar::TaskSyncFailed>().and_then(|t| t.calendars);
                if let Some(k) = calendars { n.changes += k.changes; n.pending_pages += k.pending_pages; }
                failed.push(format!("{}: {e:#}", name(&it)));
            }
        }
    }
    (n, failed)
}

/// The status line after syncing: the changes, or every failure.
pub(crate) fn sync_result(what: &str, n: thurn_pim::SyncOutcome, failed: Vec<String>) -> anyhow::Result<String> {
    if failed.is_empty() {
        Ok(format!("{what} synced ({n})"))
    } else {
        Err(anyhow::anyhow!("{what}: {n}; failed: {}", failed.join("; ")))
    }
}

#[test]
fn paged_sync_reports_progress_without_hiding_real_errors() {
    let run = |fail: bool| sync_each([1, 2, 3], |i| i.to_string(), |i| {
        anyhow::ensure!(!fail || *i != 3, "offline");
        Ok(thurn_pim::SyncOutcome { changes: *i, pending_pages: if *i == 1 { 200 } else { 0 } })
    });
    let (outcome, failed) = run(false);
    assert_eq!(sync_result("calendars", outcome, failed).unwrap(), "calendars synced (6 changes, continuing at next sync)");
    let (outcome, failed) = run(true);
    let error = sync_result("contacts", outcome, failed).unwrap_err().to_string();
    assert!(error.contains("3 changes") && error.contains("3: offline"));
}

#[test]
fn queue_runs_in_order_and_reports_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths { config_file: tmp.path().join("config.toml"), data_dir: tmp.path().join("data") };
    let mut jobs = Jobs::new(&toml::from_str("").unwrap(), &paths);
    let (tx, rx) = std::sync::mpsc::channel();
    jobs.run("First", move |_, _| { tx.send(()).unwrap(); Ok("saved".into()) });
    let status = jobs.run("Second", move |_, _| { rx.try_recv().unwrap(); anyhow::bail!("offline") });
    assert!(status.contains("after the one running"));
    let mut results = vec![];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while jobs.busy() {
        if let Some(r) = jobs.poll() { results.push(r); }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(results.iter().any(|(_, failed)| *failed));
    assert_eq!(results.into_iter().map(|(s, _)| s).collect::<Vec<_>>().join("  ·  "), "saved  ·  offline");
}
