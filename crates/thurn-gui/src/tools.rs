//! Display account activity and manage OpenPGP keys and S/MIME certificates with GnuPG.

use crate::Gui;
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::crypto::{self, KeyInfo, Protocol};
use std::cell::RefCell;
use std::rc::Rc;

pub struct Entry {
    pub at: jiff::Zoned,
    pub text: String,
    pub error: bool,
}

/// Keep the open Activity window’s list available for incoming entries.
pub struct ActivityWindow {
    window: gtk::Window,
    list: gtk::ListBox,
    cancel_scan: gtk::Button,
}

fn activity_row(e: &Entry) -> gtk::ListBoxRow {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    b.append(&gtk::Label::builder().label(e.at.strftime("%H:%M:%S").to_string()).css_classes(["dim"]).build());
    let (account, text) = e.text.split_once(": ").unwrap_or(("", &e.text));
    b.append(&gtk::Label::builder().label(account).width_chars(14).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
    let t = gtk::Label::builder().label(text).xalign(0.0).hexpand(true).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build();
    if e.error {
        t.add_css_class("error");
    }
    b.append(&t);
    let r = gtk::ListBoxRow::new();
    r.set_child(Some(&b));
    r
}

impl Gui {
    /// Keep activity entries even when the Activity window is closed.
    pub(crate) fn record_activity(&self, text: &str, error: bool) {
        let e = Entry { at: jiff::Zoned::now(), text: text.to_string(), error };
        if let Some(w) = self.windows.activity.borrow().as_ref() {
            w.list.prepend(&activity_row(&e));
            w.cancel_scan.set_visible(self.scan_cancellable());
        }
        let mut a = self.activity.borrow_mut();
        a.push_back(e);
        while a.len() > 1000 {
            a.pop_front();
        }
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
            list.prepend(&activity_row(e));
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

    pub(crate) fn keys_window(self: &Rc<Self>) {
        let window = gtk::Window::builder().title("Keys — thurn").default_width(820).default_height(560).transient_for(&self.window).build();
        let tabs = gtk::Notebook::new();
        let status = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["statusbar"]).build();
        for p in [Protocol::Pgp, Protocol::Smime] {
            let page = KeyPage::new(self, &window, p, &status);
            tabs.append_page(&page.root, Some(&gtk::Label::new(Some(if p == Protocol::Pgp { "OpenPGP" } else { "S/MIME" }))));
            page.fill();
            // Button callbacks own the tab state for the lifetime of the window.
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
        b.append(&tabs);
        b.append(&status);
        window.set_child(Some(&b));
        window.present();
    }
}

struct KeyPage {
    root: gtk::Box,
    list: gtk::ListBox,
    protocol: Protocol,
    keys: RefCell<Vec<KeyInfo>>,
    status: gtk::Label,
}

fn when(t: i64) -> String {
    thurn_core::format_local(t, "%Y-%m-%d")
}

/// Group fingerprints in fours for verbal verification.
fn grouped(fpr: &str) -> String {
    fpr.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).to_string()).collect::<Vec<_>>().join(" ")
}

impl KeyPage {
    fn new(gui: &Rc<Gui>, window: &gtk::Window, protocol: Protocol, status: &gtk::Label) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(8);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        root.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let import = gtk::Button::with_label("Import…");
        let export = gtk::Button::with_label(if protocol == Protocol::Pgp { "Export Public Key…" } else { "Export Certificate…" });
        let lookup = gtk::Button::with_label("Look Up by Address…");
        lookup.set_tooltip_text(Some("Look up the key via WKD, then the keyserver"));
        lookup.set_visible(protocol == Protocol::Pgp);
        let delete = gtk::Button::with_label("Delete…");
        delete.set_tooltip_text(Some("Delete a correspondent's key. Use gpg to delete your own keys."));
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh the key list"));
        for w in [import.upcast_ref::<gtk::Widget>(), export.upcast_ref(), lookup.upcast_ref(), delete.upcast_ref()] {
            bar.append(w);
        }
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bar.append(&spacer);
        bar.append(&refresh);
        root.append(&bar);
        let page = Rc::new(KeyPage { root, list, protocol, keys: RefCell::new(vec![]), status: status.clone() });

        let p = page.clone();
        refresh.connect_clicked(move |_| p.fill());
        let (p, w) = (page.clone(), window.clone());
        import.connect_clicked(move |_| {
            let d = gtk::FileDialog::builder().title("Import Keys").build();
            let p2 = p.clone();
            d.open(Some(&w), None::<&gio::Cancellable>, move |f| {
                let Some(path) = f.ok().and_then(|f| f.path()) else { return };
                match std::fs::read(&path).map_err(anyhow::Error::from).and_then(|data| crypto::import_keys(p2.protocol, &data)) {
                    Ok((new, same)) => p2.say(&format!("{}: {new} new, {same} already here", path.display()), false),
                    Err(e) => p2.say(&format!("{e:#}"), true),
                }
                p2.fill();
            });
        });
        let (p, w) = (page.clone(), window.clone());
        export.connect_clicked(move |_| {
            let Some(k) = p.selected() else { return p.say("choose a key first", false) };
            let name = k.uids.first().and_then(|u| u.split('<').nth(1)).map(|a| a.trim_end_matches('>').to_string()).unwrap_or_else(|| k.fingerprint.clone());
            let d = gtk::FileDialog::builder().title("Export").initial_name(format!("{name}.{}", if p.protocol == Protocol::Pgp { "asc" } else { "pem" })).build();
            let (p2, fpr) = (p.clone(), k.fingerprint.clone());
            d.save(Some(&w), None::<&gio::Cancellable>, move |f| {
                let Some(path) = f.ok().and_then(|f| f.path()) else { return };
                match crypto::export_key(p2.protocol, &fpr).and_then(|data| Ok(std::fs::write(&path, data)?)) {
                    Ok(()) => p2.say(&format!("saved {} (the public part only)", path.display()), false),
                    Err(e) => p2.say(&format!("{e:#}"), true),
                }
            });
        });
        let (p, w) = (page.clone(), window.clone());
        delete.connect_clicked(move |_| {
            let Some(k) = p.selected() else { return p.say("choose a key first", false) };
            if k.secret {
                return p.say("Use gpg to delete your own key.", true);
            }
            let p2 = p.clone();
            let who = k.uids.first().cloned().unwrap_or_else(|| k.fingerprint.clone());
            crate::dialogs::confirm(&w, &format!("Delete the key for {who}?"), "Import the key again to encrypt mail to this recipient or verify their signatures.", "Delete Key", move || {
                match crypto::delete_key(p2.protocol, &k.fingerprint) {
                    Ok(()) => p2.say("deleted", false),
                    Err(e) => p2.say(&format!("{e:#}"), true),
                }
                p2.fill();
            });
        });
        let (p, w, g) = (page.clone(), window.clone(), Rc::downgrade(gui));
        lookup.connect_clicked(move |_| {
            let Some(g) = g.upgrade() else { return };
            let (p2, server) = (p.clone(), g.cfg().keyserver().to_string());
            crate::dialogs::ask_text(&w, "Look Up a Key", "An address (or a fingerprint):", "", "Look Up", move |what| {
                p2.say(&format!("asking for {what}…"), false);
                let s = server.clone();
                let p3 = Rc::downgrade(&p2);
                crate::jobs::run("key-lookup", move || Ok(crypto::fetch_keys(&[what], &s)), move |result| {
                    let Some(p3) = p3.upgrade() else { return };
                    let results = match result { Ok(list) => list, Err(e) => return p3.say(&e, true) };
                    for (who, r) in results {
                        match r {
                            Ok(fprs) => p3.say(&format!("{who}: imported {}", fprs.join(", ")), false),
                            Err(e) => p3.say(&format!("{who}: {e:#}"), true),
                        }
                    }
                    p3.fill();
                });
            });
        });
        page
    }

    fn say(&self, text: &str, error: bool) { crate::dialogs::show_status(&self.status, text, error); }

    fn selected(&self) -> Option<KeyInfo> {
        let i = self.list.selected_row()?.index();
        self.keys.borrow().get(i as usize).cloned()
    }

    fn fill(&self) {
        self.list.remove_all();
        let keys = match crypto::list_keys(self.protocol) {
            Ok(k) => k,
            Err(e) => {
                self.say(&format!("{e:#}"), true);
                vec![]
            }
        };
        if keys.is_empty() {
            self.list.append(&gtk::Label::builder().label("No keys yet.").css_classes(["dim"]).margin_top(12).build());
        }
        for k in &keys {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            b.set_margin_top(4);
            b.set_margin_bottom(4);
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let name = gtk::Label::builder().label(k.uids.first().cloned().unwrap_or_default()).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            name.add_css_class("account");
            head.append(&name);
            let state = if k.revoked {
                "revoked"
            } else if k.expired {
                "expired"
            } else if k.disabled {
                "disabled"
            } else if k.secret {
                "yours"
            } else {
                match k.validity.as_str() {
                    "full" => "trusted",
                    "marginal" => "marginally trusted",
                    _ => "not certified",
                }
            };
            let st = gtk::Label::builder().label(state).css_classes(["dim"]).build();
            if k.revoked || k.expired || k.disabled {
                st.add_css_class("warn");
            }
            head.append(&st);
            b.append(&head);
            for u in k.uids.iter().skip(1) {
                b.append(&gtk::Label::builder().label(u).xalign(0.0).css_classes(["dim"]).build());
            }
            let uses = [(k.can_sign, "signs"), (k.can_encrypt, "encrypts")].iter().filter(|(y, _)| *y).map(|(_, w)| *w).collect::<Vec<_>>().join(", ");
            let expires = k.expires.map(|t| format!("expires {}", when(t))).unwrap_or_else(|| "never expires".into());
            let fp = gtk::Label::builder()
                .label(format!("{}   ·   made {}   ·   {expires}   ·   {uses}", grouped(&k.fingerprint), when(k.created)))
                .xalign(0.0)
                .wrap(true)
                .selectable(true)
                .css_classes(["dim"])
                .build();
            fp.add_css_class("monospace");
            b.append(&fp);
            self.list.append(&b);
        }
        *self.keys.borrow_mut() = keys;
    }
}
