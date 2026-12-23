use super::*;
pub(crate) use thurn_app::activity::*;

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
        if let Some(t) = e.last_ok { times.push(format!("Last success {}", thurn_base::format_local(t, "%b %d %H:%M:%S"))); }
        if let Some(t) = e.retry { times.push(format!("Retry scheduled for {}", thurn_base::format_local(t, "%H:%M:%S"))); }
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
    pub(crate) fn show_activity(&self, e: &Entry, replaced: Option<usize>) {
        let window = self.windows.activity.borrow();
        let Some(w) = window.as_ref() else { return };
        let mut expanded = false;
        if let Some(row) = replaced.and_then(|i| w.list.row_at_index(i as i32)) {
            expanded = row.child().and_then(|b| b.last_child()).and_then(|b| b.last_child())
                .and_downcast::<gtk::Expander>().is_some_and(|d| d.is_expanded());
            w.list.remove(&row);
        }
        w.list.prepend(&activity_row(self, e, expanded));
        w.cancel_scan.set_visible(self.scan_cancellable());
        if let Some(row) = w.list.row_at_index(1000) { w.list.remove(&row); }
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
