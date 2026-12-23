//! Manual ClamAV jobs. Only the worker reads Maildir files or runs ClamAV.
use crate::{App, config::ClamMode, filters::{Filters, ScanProgress, ScanScope, SelectedScan}, jobs, runtime, store::Store};
use std::{sync::{Arc, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};

pub enum Target {
    Message { id: i64, fetch: bool, batch: bool },
    Folder(i64),
    Account(String),
}

fn describe(p: ScanProgress) -> String {
    let done = p.scanned + p.skipped + p.failed;
    let mut text = match p.total {
        Some(1) => format!("{done} of 1 message processed"),
        Some(n) => format!("{done} of {n} messages processed"),
        None if p.scanned == 1 => "1 message scanned".to_string(),
        None => format!("{} messages scanned", p.scanned),
    };
    if p.skipped > 0 {
        text.push_str(&format!(", {} skipped", p.skipped));
    }
    if p.failed > 0 {
        text.push_str(&format!(", {} failed", p.failed));
    }
    if p.blocked > 0 {
        text.push_str(&format!(", {} blocked", p.blocked));
    }
    if let Some(result) = p.selected {
        let verdict = match result {
            SelectedScan::Clean => "no threats found",
            SelectedScan::Blocked => "threat detected",
            SelectedScan::Failed => "scan incomplete",
            SelectedScan::AlreadyScanned => "already scanned",
        };
        return format!("Selected message — {verdict}. Total — {text}");
    }
    text
}

impl App {
    pub fn cancel_scan(&self) {
        if let Some(stop) = self.manual_scan.borrow().as_ref()
            && !stop.swap(true, Ordering::AcqRel)
        {
            self.record_activity("ClamAV: Cancelling after the current scan operation…", false);
        }
    }

    pub fn start_scan(&self, target: Target, rescan: bool) -> bool {
        if self.manual_scan.borrow().is_some() {
            self.set_status(
                "A ClamAV scan is already running. See Activity for progress.",
                false,
            );
            return false;
        }
        let cfg = self.cfg();
        if cfg.filters.virus == ClamMode::Off {
            return false;
        }
        let mut selected = None;
        let label = match &target {
            Target::Message { id, batch, .. } => {
                selected = Some(*id);
                if *batch && cfg.filters.batch_size() > 1 {
                    "message batch".to_string()
                } else {
                    "message".to_string()
                }
            }
            Target::Folder(id) => {
                let Some(f) = self.folder_state.list.borrow().iter().find(|f| f.id == *id).cloned() else {
                    return false;
                };
                format!("{} / {}", self.account_label(&f.account), f.name)
            }
            Target::Account(name) => self.account_label(name),
        };
        let action = if rescan { "rescan" } else { "scan" };
        let title = format!("ClamAV: {label} · {action}");
        self.set_status("ClamAV scan started. See Activity for progress.", false);
        let file = selected.and_then(|id| self.files.borrow().get(&id).cloned());
        let paths = self.paths.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.manual_scan.replace(Some(stop.clone()));
        self.scan_activity(format!("{title} started"), false, None);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let heading = title.clone();
            let cancel = stop.clone();
            let (tx, progress) = async_channel::unbounded();
            let finished = jobs::start("scan", move || -> anyhow::Result<ScanProgress> {
                let filters = Filters::detect(&cfg, &paths);
                let store = Store::open(&paths)?;
                let scope = match &target {
                    Target::Account(name) => ScanScope::Account(name),
                    Target::Folder(id) => ScanScope::Folder(*id),
                    Target::Message { id, fetch, batch } => {
                        if *fetch {
                            anyhow::ensure!(filters.has_scanner(), "ClamAV is unavailable");
                            let name = store
                                .account_of(*id)?
                                .ok_or_else(|| anyhow::anyhow!("No account for this message"))?;
                            crate::send::block_on(crate::actions::complete(
                                cfg.account(&name)?,
                                &paths,
                                *id,
                            ))?;
                        }
                        ScanScope::Message {
                            id: *id,
                            file: file.as_ref().map(|bytes| bytes.as_slice()),
                            count: if *batch { cfg.filters.batch_size() } else { 1 },
                        }
                    }
                };
                let mut last = None;
                let mut waiting = selected.is_some();
                filters.scan(&store, scope, rescan, &cancel, |p| {
                    let first = waiting && p.selected.is_some();
                    waiting &= !first;
                    if !first && last.is_some_and(|t: Instant| t.elapsed() < Duration::from_secs(3)) {
                        return;
                    }
                    last = Some(Instant::now());
                    let text = format!("{heading} · {}", describe(p));
                    let _ = tx.try_send((text, p.blocked > 0 || p.failed > 0, p.total.map(|n| (p.scanned + p.failed + p.skipped, n)), first));
                })
            });
            // Channel closes with the worker, so progress always lands before the outcome.
            while let Ok((text, error, done, first)) = progress.recv().await {
                let Some(g) = weak.upgrade() else { return };
                g.scan_activity(text, error, done);
                if first && let Some(id) = selected { g.ui(|ui| ui.message_scanned(Some(id))); }
            }
            let result = match finished {
                Ok(rx) => jobs::result(rx).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Scanner stopped"))),
                Err(_) => Err(anyhow::anyhow!("Scanner stopped")),
            };
            let Some(g) = weak.upgrade() else { return };
            g.manual_scan.take();
            let (text, error) = match result {
                Ok(p) => {
                    let outcome = if stop.load(Ordering::Acquire) {
                        "cancelled"
                    } else {
                        "finished"
                    };
                    (
                        format!("{title} {outcome} · {}", describe(p)),
                        p.blocked > 0 || p.failed > 0,
                    )
                }
                Err(e) => (format!("{title} failed · {e:#}"), true),
            };
            g.background_status(&text, error);
            g.scan_activity(text, error, None);
            g.checks.notify();
            g.ui(|ui| ui.message_scanned(selected));
        });
        true
    }

    pub fn scan_cancellable(&self) -> bool {
        self.manual_scan.borrow().as_ref().is_some_and(|stop| !stop.load(Ordering::Acquire))
    }
}
