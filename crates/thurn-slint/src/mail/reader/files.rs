//! Attachments: scan state, open, save, drag out, and files shared as links.
use super::pane::{Pane, model, on};
use crate::{Gui, shared_files, ui::mail::{File, Scan, SharedFile, Tone}, windows::Frame};
use slint::Model;
use std::{cell::{Cell, RefCell}, rc::Rc, time::{Duration, SystemTime}};
use thurn_app::{config::ClamMode, mailbox::scans::Target, reader::ScanBanner, runtime, sidebar::size_text};
use thurn_mail::{filters::{UNSCANNED_WARNING, malware_warning}, sharing::Link};
use thurn_store::{attachments::{Attachment, save_only}, store::Store};

#[derive(Default)]
pub struct State {
    id: Cell<i64>,
    items: RefCell<Rc<Vec<Attachment>>>,
    hash: RefCell<String>,
    /// Bytes were decrypted, so a drag must not write them to disk.
    decrypted: Cell<bool>,
    partial: Cell<bool>,
    shared: RefCell<Vec<Link>>,
    /// The window was opened for its attachments.
    pub wanted: Cell<bool>,
    /// Waits for a verdict from another window, the CLI or a running batch.
    watch: RefCell<Option<runtime::Timer>>,
}

impl State {
    pub fn stop_watch(&self) { self.watch.take(); }

    #[cfg(test)]
    pub fn hash(&self) -> String { self.hash.borrow().clone() }
}

pub fn connect(pane: &Rc<Pane>) {
    on!(pane, on_scan_clicked, |p| p.scan());
    on!(pane, on_rescan_clicked, |p| p.rescan());
    on!(pane, on_open_file, |p, i| p.access(i as usize, false));
    on!(pane, on_save_file, |p, i| p.access(i as usize, true));
    // shortcut: winit starts no drag to other programs, use its drag source once a release has one
    #[cfg(target_os = "macos")]
    on!(pane, on_drag_file, |p, i| p.drag_out(i as usize));
    on!(pane, on_shared_run, |p, i, op| p.run_shared(i as usize, &op));
}

fn summary(items: &[Attachment]) -> String {
    let mut files: Vec<_> = items.iter().filter(|a| !a.content_type.to_ascii_lowercase().starts_with("image/")).collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.size));
    let names: Vec<_> = files.iter().take(3).map(|a| a.name.as_str()).collect();
    let count = if items.len() == 1 { "1 attachment".to_owned() } else { format!("{} attachments", items.len()) };
    let more = if files.len() > 3 { ", …" } else { "" };
    let named = if names.is_empty() { String::new() } else { format!(": {}{more}", names.join(", ")) };
    format!("{count} · {}{named}", size_text(items.iter().map(|a| a.size).sum()))
}

fn modified(path: &std::path::Path) -> Option<SystemTime> { path.metadata().and_then(|m| m.modified()).ok() }

impl Pane {
    pub fn clear_files(&self) {
        self.files.stop_watch();
        self.files.items.take();
        self.files.shared.take();
        self.ui.set_files_label("".into());
        self.ui.set_files_open(false);
        self.ui.set_files(model([]));
        self.ui.set_shared(model([]));
        self.ui.set_rescan("".into());
    }

    fn tray(&self, status: &str, on: bool) {
        self.ui.set_files_status(status.into());
        self.ui.set_files_on(on);
    }

    pub fn set_files(self: &Rc<Self>, g: &Gui, id: i64, items: Vec<Attachment>, hash: String, decrypted: bool, scan: Option<ScanBanner>) {
        let open = self.ui.get_files_open() && !self.ui.get_held();
        self.clear_files();
        self.tray("", true);
        if items.is_empty() { return; }
        let partial = items.iter().any(|a| a.on_server);
        let ui = &self.ui;
        ui.set_save_all(items.len() > 1);
        if !partial && g.cfg().filters.virus != ClamMode::Off {
            if matches!(scan, None | Some(ScanBanner::Blocked(_))) { self.offer_rescan(); }
            if scan.is_none() { self.tray("Scanned", true); }
        }
        ui.set_files(model(items.iter().map(|a| {
            let run = save_only(&a.name, &a.content_type);
            File {
                name: a.name.as_str().into(), can_open: !run,
                details: format!("{}{}{}", size_text(a.size), if a.on_server { " · on server" } else { "" }, if run { " · Save only (can run code)" } else { "" }).into(),
            }
        })));
        ui.set_files_label(summary(&items).into());
        // Same message again keeps its list open.
        ui.set_files_open(open || self.files.wanted.get());
        let s = &self.files;
        s.id.set(id);
        s.hash.replace(hash);
        s.decrypted.set(decrypted);
        s.partial.set(partial);
        s.items.replace(items.into());
        if let Some(scan) = scan { self.show_scan(scan); }
    }

    fn offer_rescan(&self) {
        self.ui.set_rescan("Rescan Attachments".into());
        self.ui.set_can_rescan(true);
    }

    fn show_scan(self: &Rc<Self>, scan: ScanBanner) {
        let partial = self.files.partial.get();
        let mut banner = Scan {
            tone: Tone::Warn, text: "Attachments haven’t been scanned.".into(), tip: "".into(),
            button: if partial { "Fetch and scan" } else { "Scan" }.into(), enabled: true,
        };
        match scan {
            ScanBanner::Pending => self.tray(if partial { "Fetch and scan first" } else { "Scan first" }, false),
            ScanBanner::Unavailable => {
                banner.text = "ClamAV is unavailable. Opening or saving an unscanned attachment requires confirmation.".into();
                self.tray("Unscanned · confirm first", true);
            }
            ScanBanner::Blocked(signature) => return self.block(&signature),
        }
        self.ui.set_scan(banner);
        // Another window can finish the scan between loading and display.
        if !self.verdict() { self.watch(None); }
    }

    fn block(self: &Rc<Self>, signature: &str) {
        let Some(g) = self.gui.upgrade() else { return };
        let s = &self.files;
        let warning = malware_warning(&g.store, s.id.get(), Some(&s.hash.borrow()), signature, &s.items.borrow());
        self.ui.set_scan(Scan { tone: Tone::Bad, text: format!("Suspicious message. {warning}").into(), tip: warning.into(), button: "".into(), enabled: false });
        self.tray("Blocked · threat detected", false);
        // A later attachment can match as well.
        self.watch(None);
    }

    fn watch(self: &Rc<Self>, last: Option<SystemTime>) {
        let Some(g) = self.gui.upgrade() else { return };
        let path = g.paths.data_dir.join(Store::SCAN_SIGNAL);
        let last = last.or_else(|| modified(&path));
        let pane = Rc::downgrade(self);
        self.files.watch.replace(Some(runtime::after(Duration::from_secs(1), move || {
            let Some(p) = pane.upgrade() else { return };
            let now = modified(&path);
            if now == last || !p.verdict() { p.watch(now); }
        })));
    }

    /// Show a new verdict. True when nothing is left to wait for.
    fn verdict(self: &Rc<Self>) -> bool {
        let Some(g) = self.gui.upgrade() else { return true };
        if self.ui.get_scan().text.is_empty() { return true; }
        let s = &self.files;
        let found = g.store.malware_scan(&s.hash.borrow());
        let Ok(Some(found)) = found else { return false };
        if !s.partial.get() { self.offer_rescan(); }
        if let Some(signature) = found {
            self.block(&signature);
            return false;
        }
        self.tray("Scanned", true);
        self.ui.set_scan(Default::default());
        self.files.stop_watch();
        // Inline images wait for the verdict too.
        if s.items.borrow().iter().any(|a| a.content_type.starts_with("image/")) { super::message_scanned(&g, Some(s.id.get())); }
        true
    }

    fn scan(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        let target = Target::Message { id: self.files.id.get(), fetch: self.files.partial.get(), batch: true };
        if !g.start_scan(target, false) { return; }
        let mut banner = self.ui.get_scan();
        banner.text = "Scanning attachments…".into();
        banner.enabled = false;
        self.ui.set_scan(banner);
        self.tray("Scanning…", false);
    }

    fn rescan(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        if !g.start_scan(Target::Message { id: self.files.id.get(), fetch: false, batch: true }, true) { return; }
        self.ui.set_rescan("Rescanning…".into());
        self.ui.set_can_rescan(false);
        self.tray("Rescanning…", false);
    }

    fn access(&self, index: usize, save: bool) {
        let item = self.files.items.borrow().get(index).cloned();
        let (Some(a), Some(g), Some(frame)) = (item, self.gui.upgrade(), self.frame.upgrade()) else { return };
        let Some(raw) = g.attachment_bytes(self.files.id.get(), a.on_server) else { return };
        runtime::spawn(async move {
            if let Err(e) = access(&g, &frame, raw, &a, save).await { g.status(&format!("{e:#}"), true); }
        });
    }

    #[cfg(target_os = "macos")]
    fn drag_out(&self, index: usize) {
        let item = self.files.items.borrow().get(index).cloned();
        let (Some(a), Some(g)) = (item, self.gui.upgrade()) else { return };
        let (id, hash) = (self.files.id.get(), self.files.hash.borrow().clone());
        if self.files.decrypted.get() { return g.status("decrypted attachments aren't written to disk for dragging; use Save As", true); }
        if g.attachment_pending(id, a.on_server) { return; }
        let (file, paths) = (g.files.borrow().get(&id).cloned(), g.paths.clone());
        runtime::spawn(async move {
            let result = thurn_app::jobs::work("drag", move || drag_copy(&paths, id, a.index, file, &hash)).await;
            match result {
                // The button may be up again by now.
                Ok(Ok(path)) => { crate::system::macos::drag_files(&[path]); }
                Ok(Err(e)) => g.status(&format!("{e:#}"), true),
                Err(_) => g.status("Export interrupted", true),
            }
        });
    }

    pub fn set_shared(&self, g: &Gui, links: Vec<Link>) {
        self.ui.set_shared(model(shared_files::rows(g, &links).into_iter().map(|r| SharedFile {
            label: r.label.into(), tip: r.tip.into(), downloadable: r.downloadable, sent: r.sent, status: r.status.into(),
            failed: false, managed: r.managed, writable: r.writable, busy: false,
        })));
        self.files.shared.replace(links);
    }

    fn run_shared(&self, index: usize, op: &str) {
        let link = self.files.shared.borrow().get(index).cloned();
        let (Some(link), Some(g), Some(frame)) = (link, self.gui.upgrade(), self.frame.upgrade()) else { return };
        let rows = self.ui.get_shared();
        let edit = move |change: &dyn Fn(&mut SharedFile)| if let Some(mut row) = rows.row_data(index) {
            change(&mut row);
            rows.set_row_data(index, row);
        };
        let busy = edit.clone();
        shared_files::run_link(&g, &frame, link, op,
            move |text, error| edit(&|r| { r.status = text.into(); r.failed = error; }),
            move |on| busy(&|r| r.busy = on));
    }
}

#[cfg(any(test, target_os = "macos"))]
pub use thurn_app::reader::attachments::drag_copy;

async fn confirm(g: &Gui, frame: &Rc<Frame>, name: &str, action: &str) -> bool {
    let yes = format!("{action} Anyway");
    g.choose(Some(frame), &format!("{action} {name}?"), UNSCANNED_WARNING, &["Cancel", &yes], None).await == 1
}

async fn access(g: &Gui, frame: &Rc<Frame>, raw: Vec<u8>, a: &Attachment, save: bool) -> anyhow::Result<()> {
    let (destination, action) = if save {
        let Some(path) = g.save_download(Some(frame), "Save Attachment", &a.name).await else { return Ok(()) };
        (Some(path), "Save")
    } else { (None, "Open") };
    g.access_file(raw, a.index, destination, async || confirm(g, frame, &a.name, action).await).await
}

pub fn save_all(g: &Rc<Gui>, frame: &Rc<Frame>, id: i64) {
    let Some(batch) = g.attachment_batch(id) else { return };
    let (g, frame) = (g.clone(), frame.clone());
    runtime::spawn(async move {
        let Some(dir) = g.pick_folder(Some(&frame), "Save Attachments Into", None).await else { return };
        let selection = batch.description();
        g.export_attachments(batch, dir, async || confirm(&g, &frame, &selection, "Save").await).await;
    });
}
