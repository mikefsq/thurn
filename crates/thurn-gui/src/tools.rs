//! Display account activity and manage OpenPGP keys and S/MIME certificates with GnuPG.

use crate::Gui;
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::crypto::{self, KeyInfo, Protocol};
use std::cell::RefCell;
use std::rc::Rc;

mod activity;
mod diagnostics;
pub(crate) use diagnostics::{copy_button, failure, diagnostics_auth_error, DoctorReport};
pub(crate) use activity::{ActivityWindow, Entry, PimBatch, Service};

impl Gui {
    pub(crate) fn keys_window(self: &Rc<Self>) {
        let window = gtk::Window::builder().title("Keys — thurn").default_width(820).default_height(560).transient_for(&self.window).build();
        let tabs = gtk::Notebook::new();
        let status = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["statusbar"]).build();
        for p in [Protocol::Pgp, Protocol::Smime] {
            let (root, page) = KeyPage::build(self, &window, p, &status);
            tabs.append_page(&root, Some(&gtk::Label::new(Some(if p == Protocol::Pgp { "OpenPGP" } else { "S/MIME" }))));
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
    gui: std::rc::Weak<Gui>,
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
    fn build(gui: &Rc<Gui>, window: &gtk::Window, protocol: Protocol, status: &gtk::Label) -> (gtk::Box, Rc<Self>) {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(8);
        let intro = gtk::Label::builder().xalign(0.).wrap(true).max_width_chars(75).build();
        intro.set_text(if protocol == Protocol::Pgp {
            "Import a public key to verify or encrypt mail. To sign, assign a private key to a sending identity."
        } else {
            "Import a certificate to verify or encrypt mail. Signing also requires the matching private key."
        });
        root.append(&intro);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        root.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let import = gtk::Button::with_label("Import…");
        import.add_css_class("suggested-action");
        let assign = gtk::Button::with_label("Assign to Identity…");
        assign.set_tooltip_text(Some("Choose a usable signing key with a private part, then review it in Settings"));
        let export = gtk::Button::with_label(if protocol == Protocol::Pgp { "Export Public Key…" } else { "Export Certificate…" });
        export.set_tooltip_text(Some("Exports only the public part. Your private key stays in GnuPG."));
        let lookup = gtk::Button::with_label("Look Up by Address…");
        lookup.set_tooltip_text(Some("Look up the key via WKD, then the keyserver"));
        lookup.set_visible(protocol == Protocol::Pgp);
        let delete = gtk::Button::with_label("Delete…");
        delete.set_tooltip_text(Some("Delete a correspondent's key. Use gpg to delete your own keys."));
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh the key list"));
        for w in [&export, &assign, &delete] { w.set_sensitive(false); }
        for w in [&import, &lookup, &export, &delete] {
            bar.append(w);
        }
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bar.append(&spacer);
        bar.append(&refresh);
        root.append(&bar);
        root.append(&assign);
        assign.set_halign(gtk::Align::Start);
        let page = Rc::new(KeyPage { gui: Rc::downgrade(gui), list, protocol, keys: RefCell::new(vec![]), status: status.clone() });
        let (weak, ex, del, a) = (Rc::downgrade(&page), export.downgrade(), delete.downgrade(), assign.downgrade());
        page.list.connect_row_selected(move |_, _| {
            let (Some(ex), Some(del), Some(a)) = (ex.upgrade(), del.upgrade(), a.upgrade()) else { return };
            let k = weak.upgrade().and_then(|p| p.selected());
            ex.set_sensitive(k.is_some());
            del.set_sensitive(k.as_ref().is_some_and(|k| !k.secret));
            a.set_sensitive(k.as_ref().is_some_and(can_assign));
        });
        let (p, win) = (page.clone(), window.downgrade());
        assign.connect_clicked(move |_| {
            if let (Some(w), Some(k), Some(gui)) = (win.upgrade(), p.selected().filter(can_assign), p.gui.upgrade()) {
                assign_key(&w, &gui, k);
            }
        });

        let p = page.clone();
        refresh.connect_clicked(move |_| p.fill());
        let (p, w) = (page.clone(), window.downgrade());
        import.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            let d = gtk::FileDialog::builder().title("Import into GnuPG").modal(true).build();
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
        let (p, w) = (page.clone(), window.downgrade());
        export.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            let Some(k) = p.selected() else { return p.say("choose a key first", false) };
            let ext = if p.protocol == Protocol::Pgp { "asc" } else { "pem" };
            let d = gtk::FileDialog::builder().title("Export Public Material Only").modal(true)
                .initial_name(format!("{}.{ext}", k.fingerprint)).build();
            let (p2, fpr) = (p.clone(), k.fingerprint.clone());
            d.save(Some(&w), None::<&gio::Cancellable>, move |f| {
                let Some(path) = f.ok().and_then(|f| f.path()) else { return };
                match crypto::export_key(p2.protocol, &fpr).and_then(|data| Ok(std::fs::write(&path, data)?)) {
                    Ok(()) => p2.say(&format!("saved {} (the public part only)", path.display()), false),
                    Err(e) => p2.say(&format!("{e:#}"), true),
                }
            });
        });
        let (p, w) = (page.clone(), window.downgrade());
        delete.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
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
        let (p, w, g) = (page.clone(), window.downgrade(), Rc::downgrade(gui));
        lookup.connect_clicked(move |_| {
            let Some(w) = w.upgrade() else { return };
            let Some(g) = g.upgrade() else { return };
            let (p2, server) = (p.clone(), g.cfg().keyserver().to_string());
            let notice = format!("Enter an email address or fingerprint. GnuPG queries the email domain first and may send the address to {server}. Fingerprints go directly to that server. Matching keys are imported.");
            crate::dialogs::ask_text(&w, "Look Up a Key", &notice, "", "Look Up", move |what| {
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
        (root, page)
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
        let empty = if self.protocol == Protocol::Pgp { "No keys yet. Choose Import or look up an address." }
            else { "No certificates yet. Choose Import to add one." };
        self.list.set_placeholder(Some(&gtk::Label::builder().label(empty).wrap(true).css_classes(["dim"]).build()));
        let cfg = self.gui.upgrade().map(|g| g.cfg());
        for k in &keys {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            b.set_margin_top(4);
            b.set_margin_bottom(4);
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let name = gtk::Label::builder().label(k.uids.first().cloned().unwrap_or_default()).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            name.add_css_class("account");
            head.append(&name);
            let state = format!("{} · {}", key_state(k), if k.secret { "Private key available" } else { "Public only" });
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
            if let Some(cfg) = &cfg {
                let assigned: Vec<_> = identities(cfg, k).into_iter().filter(|id| id.assigned).map(|id| id.label).collect();
                if !assigned.is_empty() {
                    b.append(&gtk::Label::builder().label(format!("Assigned to {}", assigned.join(", "))).wrap(true).xalign(0.).build());
                }
            }
            self.list.append(&b);
        }
        *self.keys.borrow_mut() = keys;
    }
}

fn can_assign(k: &KeyInfo) -> bool {
    k.secret && k.can_sign && !k.revoked && !k.disabled && !k.expired
}

fn key_state(k: &KeyInfo) -> &'static str {
    if k.revoked { return "Revoked"; }
    if k.expired { return "Expired"; }
    if k.disabled { return "Disabled"; }
    match k.validity.as_str() {
        "yours" => "Ultimate trust",
        "full" => "Fully trusted",
        "marginal" => "Marginal trust",
        "never" => "Untrusted",
        _ => "Trust unknown",
    }
}

struct Identity {
    account: String,
    index: usize,
    address: String,
    label: String,
    assigned: bool,
}

fn identities(cfg: &thurn_core::config::Config, k: &KeyInfo) -> Vec<Identity> {
    let mut result = vec![];
    for a in cfg.mail_accounts() {
        for (index, id) in a.identities.iter().enumerate() {
            let assigned = id.key_for(k.protocol).is_some_and(|s| s.replace(' ', "").eq_ignore_ascii_case(&k.fingerprint));
            result.push(Identity { account: a.name.clone(), index, address: id.address.clone(),
                label: format!("{} · {}", id.address, a.label()), assigned });
        }
    }
    result
}

fn assign_key(parent: &gtk::Window, gui: &Rc<Gui>, key: KeyInfo) {
    let items = identities(&gui.cfg(), &key);
    if items.is_empty() {
        return gtk::AlertDialog::builder().message("Add a sending identity in Settings first.").build().show(Some(parent));
    }
    let w = gtk::Window::builder().title("Assign a Signing Key").modal(true).transient_for(parent)
        .destroy_with_parent(true).default_width(470).build();
    let area = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(10)
        .margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    w.set_child(Some(&area));
    let question = format!("Check that this key belongs to your sending address.\n{}\n{}",
        key.uids.first().map_or("", String::as_str), grouped(&key.fingerprint));
    area.append(&gtk::Label::builder().label(question).wrap(true).max_width_chars(54).selectable(true).xalign(0.).build());
    let picker = gtk::DropDown::from_strings(&items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>());
    picker.set_selected(gtk::INVALID_LIST_POSITION);
    area.append(&picker);
    area.append(&gtk::Label::builder().label("Save in Settings to replace the fingerprint for that identity. Signing preferences stay unchanged.").wrap(true).xalign(0.).build());
    let bar = gtk::Box::builder().spacing(6).halign(gtk::Align::End).build();
    let cancel = gtk::Button::with_label("Cancel");
    let review = gtk::Button::with_label("Review in Settings…");
    review.set_sensitive(false);
    let b = review.downgrade();
    picker.connect_selected_notify(move |p| if let Some(b) = b.upgrade() { b.set_sensitive(p.selected() != gtk::INVALID_LIST_POSITION); });
    let window = w.downgrade();
    cancel.connect_clicked(move |_| if let Some(w) = window.upgrade() { w.close(); });
    let (window, gui) = (w.downgrade(), Rc::downgrade(gui));
    review.connect_clicked(move |_| {
        let (Some(gui), Some(id)) = (gui.upgrade(), items.get(picker.selected() as usize)) else { return };
        if let Some(w) = window.upgrade() { w.close(); }
        crate::settings::Settings::review_key(&gui, id.account.clone(), id.index, id.address.clone(), key.clone());
    });
    bar.append(&cancel);
    bar.append(&review);
    area.append(&bar);
    w.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> KeyInfo {
        KeyInfo {
            protocol: Protocol::Pgp, fingerprint: "A012".repeat(10), uids: vec!["second@example.org".into()],
            secret: true, created: 0, expires: None, validity: "full".into(), revoked: false,
            expired: false, disabled: false, can_sign: true, can_encrypt: true,
        }
    }

    #[test]
    fn signing_requires_a_usable_private_key() {
        let key = sample();
        assert!(can_assign(&key));
        assert_eq!(key_state(&key), "Fully trusted");
        assert!(!can_assign(&KeyInfo { secret: false, ..sample() }));
        assert!(!can_assign(&KeyInfo { can_sign: false, ..sample() }));
        for (key, state) in [(KeyInfo { revoked: true, ..sample() }, "Revoked"),
            (KeyInfo { expired: true, ..sample() }, "Expired"), (KeyInfo { disabled: true, ..sample() }, "Disabled")] {
            assert_eq!(key_state(&key), state);
            assert!(!can_assign(&key));
        }
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn review_signing_identity_before_saving() -> anyhow::Result<()> {
        use crate::{compose::find_button, live::tests::{test_mailboxes, wait}, local_pim_test::find};
        let (_app, gui, ..) = test_mailboxes()?;
        let file = &gui.paths.config_file;
        let before = std::fs::read(file)?;
        let window = |name: &str| gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.title().is_some_and(|s| s.starts_with(name))).unwrap();
        assign_key(gui.window.upcast_ref(), &gui, sample());
        let dialog = window("Assign a Signing Key");
        let review = find_button(dialog.upcast_ref(), "Review in Settings…").unwrap();
        assert!(!review.is_sensitive());
        find(dialog.upcast_ref(), &|_: &gtk::DropDown| true).unwrap().set_selected(1);
        assert!(review.is_sensitive());
        review.emit_clicked();
        let settings = window("Settings");
        let fingerprint = sample().fingerprint;
        wait(|| find(settings.upcast_ref(), &|e: &gtk::Entry| e.text() == fingerprint && e.is_mapped()).is_some());
        assert_eq!(before, std::fs::read(file)?);
        find_button(settings.upcast_ref(), "Save").unwrap().emit_clicked();
        let saved = || thurn_core::config::Config::load_for_setup(file).unwrap();
        wait(|| identities(&saved(), &sample())[1].assigned);
        assert!(!identities(&saved(), &sample())[0].assigned);
        settings.close();
        gui.window.close();
        Ok(())
    }
}
