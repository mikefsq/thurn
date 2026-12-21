use super::*;
use thurn_core::sync::MailUpdate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service { Mail, Calendar, Tasks, Contacts, Downloads, ClamAV }

pub struct Entry {
    pub at: jiff::Zoned,
    pub text: String,
    pub error: bool,
    pub(super) scope: Option<(String, Service)>,
    pub(super) count: usize,
    pub(super) last_ok: Option<i64>,
    pub(super) retry: Option<i64>,
    pub(super) progress: Option<(usize, usize)>,
}

impl Entry {
    fn new(text: String, error: bool) -> Self {
        Self { at: jiff::Zoned::now(), text, error, scope: None, count: 1, last_ok: None, retry: None, progress: None }
    }

    fn scoped(mut self, key: String, service: Service) -> Self {
        self.scope = Some((key, service));
        self
    }

    pub(super) fn is_scan(&self) -> bool {
        matches!(self.scope, Some((_, Service::ClamAV)))
    }

    fn merge(&mut self, old: &Self) {
        if self.error && old.error && !self.is_scan() { self.count += old.count; }
        if self.last_ok.is_none() { self.last_ok = old.last_ok; }
    }
}

/// Keep even a zero-change check for the last-success time without triggering a contacts reload.
#[derive(Default)]
pub(crate) struct PimBatch(Vec<PimResult>);

struct PimResult {
    key: String,
    result: Result<thurn_core::SyncOutcome, String>,
    pending: bool,
    /// Tasks failed after this account's calendars had finished.
    tasks: bool,
}

impl PimBatch {
    pub fn add(&mut self, key: String, result: anyhow::Result<thurn_core::SyncOutcome>) -> bool {
        let pending = match &result {
            Err(e) => thurn_core::sync::network::interrupted(e),
            Ok(sync) => sync.pending_pages > 0,
        };
        let failed = result.as_ref().err().and_then(|e| e.downcast_ref::<thurn_core::calendar::TaskSyncFailed>());
        let tasks = failed.is_some();
        if let Some(calendars) = failed.and_then(|f| f.calendars) {
            self.0.push(PimResult { key: key.clone(), result: Ok(calendars), pending: calendars.pending_pages > 0, tasks: false });
        }
        self.0.push(PimResult { key, result: result.map_err(|e| format!("{e:#}")), pending, tasks });
        pending
    }

    pub fn finish(self, gui: &Gui, service: Service, lines: &mut Vec<(String, bool)>) {
        let online = gui.connectivity.network.online();
        let next = match service {
            Service::Calendar | Service::Tasks => gui.calendar_sync.retry_in(),
            Service::Contacts => gui.contact_sync.retry_in(),
            _ => None,
        };
        let failed: std::collections::HashSet<_> = self.0.iter().filter(|r| r.tasks).map(|r| r.key.clone()).collect();
        for PimResult { key, result, pending, tasks } in self.0 {
            let service = if tasks { Service::Tasks } else { service };
            if pending && result.is_err() && !online { continue; }
            let error = result.is_err();
            let changed = result.as_ref().is_ok_and(|r| r.changes > 0 || r.pending_pages > 0);
            let detail = result.map(|s| s.to_string()).unwrap_or_else(|e| e);
            if error || changed { lines.push((format!("{}: {service:?}: {detail}", gui.account_label(&key)), error)); }
            // A full success also clears an earlier task failure.
            if service == Service::Calendar && !error && !failed.contains(&key)
                && gui.activity.borrow().iter().any(|e| e.error && matches!(&e.scope, Some((k, Service::Tasks)) if *k == key))
            {
                gui.push_activity(Entry::new("Tasks are syncing again".into(), false).scoped(key.clone(), Service::Tasks));
            }
            let mut entry = Entry::new(detail, error).scoped(key, service);
            if pending && online {
                entry.retry = next.map(|delay| entry.at.timestamp().as_second() + delay.as_secs() as i64);
            }
            gui.push_activity(entry);
        }
    }
}

/// Keep the open Activity window’s list available for incoming entries.
pub struct ActivityWindow {
    pub(crate) window: gtk::Window,
    list: gtk::ListBox,
    cancel_scan: gtk::Button,
}

fn activity_row(gui: &Gui, e: &Entry, expanded: bool) -> gtk::ListBoxRow {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    b.set_margin_top(4);
    b.set_margin_bottom(4);
    b.append(&gtk::Label::builder().label(e.at.strftime("%H:%M:%S").to_string()).valign(gtk::Align::Start).css_classes(["dim"]).build());
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).hexpand(true).build();
    let mut summary = match &e.scope {
        Some((key, service)) if !key.is_empty() => {
            let account = gui.account_label(key);
            let status = if e.error { super::failure(&e.text) } else { &e.text };
            format!("{account} · {service:?} · {status}")
        }
        _ => e.text.clone(),
    };
    if e.count > 1 { summary += &format!(" · {} attempts", e.count); }
    let label = |s: &str| gtk::Label::builder().label(s).xalign(0.).wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build();
    if e.error {
        let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
        icon.add_css_class("warn");
        icon.set_valign(gtk::Align::Start);
        b.append(&icon);
    }
    content.append(&label(&summary));
    if (e.error || e.retry.is_some()) && e.scope.is_some() && !e.is_scan() {
        let mut times = vec![];
        if let Some(t) = e.last_ok { times.push(format!("Last success {}", thurn_core::format_local(t, "%b %d %H:%M:%S"))); }
        if let Some(t) = e.retry { times.push(format!("Retry scheduled for {}", thurn_core::format_local(t, "%H:%M:%S"))); }
        if !times.is_empty() { content.append(&label(&times.join(" · "))); }
        if e.error {
            content.append(&gtk::Expander::builder().label("Details").expanded(expanded).child(&label(&e.text)).build());
        }
    }
    if let Some((done, total)) = e.progress && total > done {
        content.append(&gtk::ProgressBar::builder().fraction(done as f64 / total as f64).build());
    }
    b.append(&content);
    gtk::ListBoxRow::builder().child(&b).build()
}

impl Gui {
    pub(crate) fn check_tooltip(&self) -> String {
        let history = self.activity.borrow();
        let mut text = String::from("Check all accounts now (F5)");
        for (i, a) in self.cfg().mail_accounts().enumerate() {
            let time = history.iter().rev().find(|e| {
                matches!(&e.scope, Some((key, Service::Mail)) if key == &a.name)
            }).and_then(|e| e.last_ok);
            let label = time.map(|t| thurn_core::format_local(t, "%b %d %H:%M:%S"))
                .unwrap_or_else(|| "No success recorded".into());
            if i == 0 { text.push_str("\n\nLast successful mail checks"); }
            text.push_str(&format!("\n{} — {label}", a.label()));
        }
        text
    }

    pub(crate) fn record_activity(&self, text: &str, error: bool) {
        self.push_activity(Entry::new(text.into(), error));
    }

    pub(crate) fn mail_activity(&self, key: String, update: MailUpdate) {
        let e = match update {
            MailUpdate::Checked(text) => {
                self.mail_sign_in_needed(&key, false);
                self.background_status(&format!("{}: {text}", self.account_label(&key)), false);
                Entry::new(text, false).scoped(key, Service::Mail)
            }
            MailUpdate::Failed { detail, retry, needs_sign_in } => {
                if needs_sign_in { self.mail_sign_in_needed(&key, true); }
                let mut e = Entry::new(detail, true).scoped(key.clone(), Service::Mail);
                e.retry = Some(e.at.timestamp().as_second() + retry.as_secs() as i64);
                e
            }
            MailUpdate::Download { folder, processed, total } => {
                let mut e = Entry::new(format!("{folder} · {processed} of {total} processed"), false).scoped(key, Service::Downloads);
                e.progress = Some((processed, total));
                e
            }
        };
        self.push_activity(e);
    }

    pub(crate) fn scan_activity(&self, text: String, error: bool, progress: Option<(usize, usize)>) {
        let mut e = Entry::new(text, error).scoped(String::new(), Service::ClamAV);
        e.progress = progress;
        self.push_activity(e);
    }

    fn push_activity(&self, mut e: Entry) {
        let mut history = self.activity.borrow_mut();
        let previous = history.iter().rposition(|old| match &e.scope {
            Some(_) => old.scope == e.scope,
            None => old.scope.is_none() && old.error == e.error && old.text == e.text,
        });
        if e.scope.is_some() && !e.is_scan() && !e.error && e.retry.is_none() && e.progress.is_none_or(|(done, total)| done >= total) {
            e.last_ok = Some(e.at.timestamp().as_second());
        }
        let window = self.windows.activity.borrow();
        let mut expanded = false;
        if let Some(i) = previous {
            if let Some(w) = window.as_ref() && let Some(row) = w.list.row_at_index((history.len() - 1 - i) as i32) {
                expanded = row.child().and_then(|b| b.last_child()).and_then(|b| b.last_child())
                    .and_downcast::<gtk::Expander>().is_some_and(|d| d.is_expanded());
                w.list.remove(&row);
            }
            e.merge(&history.remove(i).unwrap());
        }
        if e.error && let Some((key, service)) = &e.scope && !key.is_empty() && e.count == 1 {
            self.background_status(&format!("{} · {service:?} · {}. See Activity.", self.account_label(key), super::failure(&e.text)), true);
        }
        if let Some(w) = window.as_ref() {
            w.list.prepend(&activity_row(self, &e, expanded));
            w.cancel_scan.set_visible(self.scan_cancellable());
            if let Some(row) = w.list.row_at_index(1000) { w.list.remove(&row); }
        }
        history.push_back(e);
        if history.len() > 1000 { history.pop_front(); }
    }

    fn scan_cancellable(&self) -> bool {
        self.manual_scan.borrow().as_ref().is_some_and(|stop| !stop.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Show newest entries first and append updates while the window is open.
    pub(crate) fn activity_window(self: &Rc<Self>) {
        if let Some(w) = self.windows.activity.borrow().as_ref() {
            w.window.present();
            return;
        }
        let window = gtk::Window::builder().title("Activity — thurn").default_width(760).default_height(520).transient_for(&self.window).build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        for e in self.activity.borrow().iter() {
            list.prepend(&activity_row(self, e, false));
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let clear = gtk::Button::with_label("Clear");
        let log = gtk::Button::with_label("Open Log File");
        bar.append(&clear);
        bar.append(&log);
        bar.append(&super::copy_button(self, None));
        let cancel_scan = gtk::Button::with_label("Cancel ClamAV Scan");
        cancel_scan.set_visible(self.scan_cancellable());
        let weak = Rc::downgrade(self);
        cancel_scan.connect_clicked(move |_| {
            if let Some(gui) = weak.upgrade() { gui.cancel_scan(); }
        });
        bar.append(&cancel_scan);
        b.append(&bar);
        window.set_child(Some(&b));
        let (g, l) = (Rc::downgrade(self), list.clone());
        clear.connect_clicked(move |_| {
            if let Some(g) = g.upgrade() {
                g.activity.borrow_mut().clear();
            }
            l.remove_all();
        });
        let file = self.paths.log();
        log.connect_clicked(move |_| {
            let _ = gio::AppInfo::launch_default_for_uri(&gio::File::for_path(&file).uri(), None::<&gio::AppLaunchContext>);
        });
        let g = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(g) = g.upgrade() {
                g.windows.activity.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        window.present();
        *self.windows.activity.borrow_mut() = Some(ActivityWindow { window, list, cancel_scan });
    }

}
