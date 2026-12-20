//! Manual ClamAV jobs. Only the worker reads Maildir files or runs ClamAV.
use crate::{GUI, Gui};
use gtk::{gio, glib};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use thurn_core::config::ClamMode;
use thurn_core::filters::{Filters, ScanProgress, ScanScope, SelectedScan};
use thurn_core::store::Store;

pub(super) enum Target {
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

impl Gui {
    pub(super) fn scan_menu(&self, section: &gio::Menu, folder: Option<&thurn_core::folder_tree::Node>) {
        section.remove_all();
        if self.cfg().filters.virus == ClamMode::Off {
            return;
        }
        let menu = gio::Menu::new();
        if self.manual_scan.borrow().is_some() {
            menu.append(Some("Cancel Scan"), Some("win.scan-cancel"));
        } else if folder.is_none() {
            if self.list.selected().is_none() {
                return;
            }
            menu.append(Some("Scan Message"), Some("win.scan-message"));
            menu.append(Some("Rescan Message"), Some("win.rescan-message"));
        } else {
            let Some(node) = folder else {
                return;
            };
            if node.key.first().is_none_or(String::is_empty) {
                return;
            }
            if node.folder.is_some() {
                menu.append(Some("Scan Folder"), Some("folder.scan-folder"));
                menu.append(Some("Rescan Folder"), Some("folder.rescan-folder"));
            }
            menu.append(Some("Scan Account"), Some("folder.scan-account"));
            menu.append(Some("Rescan Account"), Some("folder.rescan-account"));
        }
        section.append_submenu(Some("ClamAV"), &menu);
    }

    pub(super) fn cancel_scan(&self) {
        if let Some(stop) = self.manual_scan.borrow().as_ref()
            && !stop.swap(true, Ordering::AcqRel)
        {
            self.record_activity("ClamAV: Cancelling after the current scan operation…", false);
        }
    }

    pub(super) fn scan_selection(&self, kind: &str, rescan: bool) {
        let target = match kind {
            "message" => {
                let Some(row) = self.list.selected() else {
                    return;
                };
                Target::Message {
                    id: row.id,
                    fetch: !row.has_body || self.store.is_partial(row.id).unwrap_or(false),
                    batch: false,
                }
            }
            "folder" => {
                let Some(f) = self.command_folder() else {
                    return;
                };
                Target::Folder(f.id)
            }
            "account" => {
                let Some(name) = self
                    .folders
                    .selected()
                    .and_then(|n| n.key.into_iter().next().filter(|key| !key.is_empty()))
                else {
                    return;
                };
                Target::Account(name)
            }
            _ => return,
        };
        self.start_scan(target, rescan);
    }

    pub(super) fn start_scan(&self, target: Target, rescan: bool) -> bool {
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
        glib::spawn_future_local(async move {
            let heading = title.clone();
            let cancel = stop.clone();
            let result = gio::spawn_blocking(move || -> anyhow::Result<ScanProgress> {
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
                            thurn_core::send::block_on(thurn_core::actions::complete(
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
                    let token = cancel.clone();
                    glib::idle_add_once(move || {
                        let Some(g) = GUI.with(|g| g.borrow().clone()) else {
                            return;
                        };
                        if !g
                            .manual_scan
                            .borrow()
                            .as_ref()
                            .is_some_and(|s| Arc::ptr_eq(s, &token))
                        {
                            return;
                        }
                        g.scan_activity(text, p.blocked > 0 || p.failed > 0, p.total.map(|n| (p.scanned + p.failed + p.skipped, n)));
                        if first && let Some(id) = selected {
                            g.refresh_scanned_message(id);
                        }
                    });
                })
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Scanner stopped")));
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
            if let Some(id) = selected {
                g.refresh_scanned_message(id);
            } else {
                g.refresh_scan_views();
            }
        });
        true
    }

    pub(super) fn refresh_scan_views(&self) {
        self.show_selected_again();
        for w in self
            .windows.messages
            .borrow()
            .iter()
            .filter_map(std::rc::Weak::upgrade)
        {
            w.body_ready(self, w.id());
        }
    }
}
