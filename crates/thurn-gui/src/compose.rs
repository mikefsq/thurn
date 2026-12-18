//! Compose mail from any configured identity. Supports address completion, message
//! security, attached or dropped files, drafts, and delayed sending with undo.

use crate::Gui;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use thurn_core::compose::{Addr, Draft, OriginalMessage, ReplyKind, parse_addrs};
use thurn_core::crypto::Protocol;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendState { Editing, Confirming, Unlocking, Queued, Submitting }

#[cfg(test)]
thread_local! {
    static UNLOCK: RefCell<Option<std::sync::mpsc::Receiver<Result<(), String>>>> = const { RefCell::new(None) };
    static SUBMIT: RefCell<Option<std::sync::mpsc::Receiver<Result<String, String>>>> = const { RefCell::new(None) };
}

pub struct Compose {
    window: gtk::Window,
    send_button: gtk::Button,
    schedule_button: gtk::Button,
    gui: Weak<Gui>,
    draft: RefCell<Draft>,
    original: Option<OriginalMessage>,
    kind: Cell<Option<ReplyKind>>,
    identities: Vec<(String, Addr)>,
    from: gtk::DropDown,
    /// A custom From address still uses the previously selected sending account.
    from_other: gtk::Entry,
    to: gtk::Entry,
    reply_to: gtk::Entry,
    priority: gtk::DropDown,
    cc: gtk::Entry,
    bcc: gtk::Entry,
    subject: gtk::Entry,
    security: gtk::DropDown,
    security_row: gtk::Box,
    updating_security: Cell<bool>,
    personal_keys: RefCell<std::collections::HashSet<String>>,
    protocol: gtk::DropDown,
    attach_box: gtk::FlowBox,
    editor: Rc<crate::richtext::RichEditor>,
    format: gtk::DropDown,
    message: gtk::Label,
    toggle: gtk::Button,
    pristine: RefCell<String>,
    state: Cell<SendState>,
    /// Address suggestions for To, Cc and Bcc.
    completion: Rc<crate::complete::AddressCompletion>,
}

const SECURITY: [&str; 5] = ["Not signed or encrypted", "Signed", "Signed and encrypted", "Encrypted when every recipient has a key", "Encrypted"];

fn list(v: &[Addr]) -> String {
    v.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ")
}

fn labelled(grid: &gtk::Grid, row: i32, label: &str, w: &impl IsA<gtk::Widget>) -> gtk::Label {
    let l = gtk::Label::builder().label(label).xalign(1.0).css_classes(["dim"]).build();
    grid.attach(&l, 0, row, 1, 1);
    grid.attach(w, 1, row, 1, 1);
    l
}

fn header_populated(check: &gtk::CheckButton, populated: bool) {
    check.set_sensitive(!populated);
    if populated {
        check.set_active(true);
    }
    check.set_tooltip_text(populated.then_some("Clear this field or reset it to its default to hide it"));
}

fn optional_header(gui: &Rc<Gui>, menu: &gtk::Box, label: &gtk::Label, field: &impl IsA<gtk::Widget>, populated: bool) -> gtk::CheckButton {
    let name = label.text().to_string();
    let check = gtk::CheckButton::with_label(&name);
    check.set_active(gui.compose_headers.borrow().contains(&name));
    header_populated(&check, populated);
    check.bind_property("active", label, "visible").sync_create().build();
    check.bind_property("active", field, "visible").sync_create().build();
    let g = Rc::downgrade(gui);
    check.connect_toggled(move |check| {
        if !check.is_sensitive() { return; }
        if let Some(gui) = g.upgrade() {
            let mut headers = gui.compose_headers.borrow_mut();
            headers.retain(|h| h != &name);
            if check.is_active() { headers.push(name.clone()); }
            drop(headers);
            gui.save_state();
        }
    });
    menu.append(&check);
    check
}

impl Compose {
    /// Route menu actions to the frontmost composer.
    pub(crate) fn window(&self) -> &gtk::Window {
        &self.window
    }

    /// Edit → Paste as Quotation: the clipboard's text, quoted, at the cursor.
    pub(crate) fn paste_quoted(self: &Rc<Self>) {
        let view = self.editor.view.clone();
        let editor = self.editor.clone();
        view.clipboard().read_text_async(gio::Cancellable::NONE, move |r| {
            let Ok(Some(text)) = r else { return };
            let buf = view.buffer();
            let mut at = buf.iter_at_mark(&buf.get_insert());
            if at.line_offset() > 0 {
                buf.insert(&mut at, "\n");
            }
            let start = buf.create_mark(None, &at, true);
            buf.insert(&mut at, text.trim_end());
            let (s, e) = (buf.iter_at_mark(&start), at);
            buf.select_range(&s, &e);
            editor.quote_level(true);
            let end = buf.iter_at_mark(&buf.get_insert());
            buf.place_cursor(&end);
            buf.delete_mark(&start);
        });
    }

    pub fn open(gui: &Rc<Gui>, draft: Draft, original: Option<OriginalMessage>, kind: Option<ReplyKind>) -> Rc<Compose> {
        let title = match (kind, &original) {
            (Some(ReplyKind::All), _) => "Reply All",
            (Some(ReplyKind::List), _) => "Reply to List",
            (Some(ReplyKind::Sender), _) => "Reply",
            (None, Some(_)) => "Forward",
            (None, None) => "New Message",
        };
        let window = gtk::Window::builder().title(format!("{title} — thurn")).default_width(900).default_height(720).build();
        // Keep the application alive while a compose window remains open.
        window.set_application(gui.window.application().as_ref());

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        bar.add_css_class("toolbar");
        let send = gtk::Button::with_label("Send");
        send.add_css_class("suggested-action");
        send.set_tooltip_text(Some("Send (Ctrl+Enter). Undo is available briefly."));
        let later = gtk::Button::with_label("Send Later…");
        later.set_tooltip_text(Some("Save in Drafts until the scheduled send time"));
        let save = gtk::Button::with_label("Save Draft");
        let template = gtk::Button::with_label("Save as Template");
        template.set_tooltip_text(Some("Save in Templates for reuse"));
        let cancel = gtk::Button::with_label("Cancel");
        let attach = gtk::Button::with_label("Attach…");
        let toggle = gtk::Button::new();
        toggle.set_visible(kind.is_some());
        for b in [&send, &later, &save, &template, &cancel] {
            bar.append(b);
        }
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        bar.append(&attach);
        bar.append(&toggle);

        let identities = identities(&gui.cfg(), &draft);
        let mut names: Vec<String> = identities.iter().map(|(acct, a)| format!("{a}   ({})", gui.account_label(acct))).collect();
        names.push("Other address…".into());
        let from = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
        from.set_hexpand(true);
        let from_other = gtk::Entry::builder().hexpand(true).placeholder_text("Name <address@example.com>").visible(false).build();
        from_other.set_tooltip_text(Some("Send through the selected account. Its server may reject an unrecognized address."));
        let from_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        from_row.append(&from);
        from_row.append(&from_other);
        let entry = |text: String| gtk::Entry::builder().text(text).hexpand(true).build();
        let to = entry(list(&draft.to));
        let cc = entry(list(&draft.cc));
        let bcc = entry(list(&draft.bcc));
        let subject = entry(draft.subject.clone());
        let reply_to = entry(list(&draft.reply_to));
        reply_to.set_placeholder_text(Some("(replies go to From)"));
        let priority = gtk::DropDown::from_strings(&["Normal priority", "High priority", "Low priority"]);
        priority.set_selected(match draft.priority {
            thurn_core::compose::Priority::High => 1,
            thurn_core::compose::Priority::Low => 2,
            thurn_core::compose::Priority::Normal => 0,
        });
        let security = gtk::DropDown::from_strings(&SECURITY);
        let protocol = gtk::DropDown::from_strings(&["OpenPGP", "S/MIME"]);
        let sec_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sec_row.append(&security);
        sec_row.append(&protocol);
        let headers = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let popover = gtk::Popover::builder().child(&headers).build();
        from_row.append(&gtk::MenuButton::builder().label("Headers").popover(&popover).build());
        let grid = gtk::Grid::builder().row_spacing(4).column_spacing(8).margin_start(10).margin_end(10).margin_top(8).margin_bottom(6).build();
        labelled(&grid, 0, "From", &from_row);
        labelled(&grid, 1, "To", &to);
        for (row, name, field) in [(2, "Cc", &cc), (3, "Bcc", &bcc), (4, "Reply-To", &reply_to)] {
            let label = labelled(&grid, row, name, field);
            let check = optional_header(gui, &headers, &label, field, !field.text().is_empty());
            field.connect_changed(move |field| header_populated(&check, !field.text().is_empty()));
        }
        labelled(&grid, 5, "Subject", &subject);
        let sec_label = labelled(&grid, 6, "Security", &sec_row);
        sec_row.bind_property("visible", &sec_label, "visible").sync_create().build();
        let label = labelled(&grid, 7, "Priority", &priority);
        let check = optional_header(gui, &headers, &label, &priority, priority.selected() != 0);
        priority.connect_selected_notify(move |priority| header_populated(&check, priority.selected() != 0));

        let attach_box = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).max_children_per_line(6).css_classes(["attachments"]).build();
        // Replies start in plain text because their quoted body is plain text.
        let editor = crate::richtext::RichEditor::new();
        crate::spell::attach(&editor.view, &gui.paths.data_dir, gui.cfg().compose.spell.as_deref());
        // Reopened HTML drafts retain inline images and rich formatting.
        let rich = draft.html.is_some()
            || if kind.is_some() || original.is_some() { false } else { gui.cfg().compose.format == thurn_core::config::Format::Rich };
        editor.bar.set_visible(false);
        editor.view.add_css_class("body");
        editor.set_rich(rich);
        match &draft.html {
            Some(h) => editor.load_html(h, &draft.inline),
            None => editor.load_plain(&draft.body),
        }
        let format = gtk::DropDown::from_strings(&["Plain Text", "Rich Text"]);
        format.set_selected(if rich { 1 } else { 0 });
        format.set_tooltip_text(Some("Rich text is sent as HTML with a plain-text version"));
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        bar.append(&format);
        let message = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["statusbar"]).build();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&bar);
        root.append(&grid);
        root.append(&attach_box);
        root.append(&editor.bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&gtk::ScrolledWindow::builder().child(&editor.view).vexpand(true).build());
        root.append(&message);
        window.set_child(Some(&root));

        let completion = crate::complete::AddressCompletion::new(gui);

        let c = Rc::new(Compose {
            window: window.clone(),
            send_button: send.clone(),
            schedule_button: later.clone(),
            gui: Rc::downgrade(gui),
            draft: RefCell::new(draft),
            original,
            kind: Cell::new(kind),
            identities,
            from,
            from_other,
            to,
            reply_to,
            priority,
            cc,
            bcc,
            subject,
            security,
            security_row: sec_row,
            personal_keys: RefCell::default(),
            updating_security: Cell::new(false),
            protocol,
            attach_box,
            editor,
            format,
            message,
            toggle,
            pristine: RefCell::new(String::new()),
            state: Cell::new(SendState::Editing),
            completion,
        });
        c.richen_signature();
        {
            let d = c.draft.borrow();
            let index = c.identities.iter().position(|(acct, a)| acct == &d.account && a.email.eq_ignore_ascii_case(&d.from.email)).unwrap_or(0);
            c.from.set_selected(index as u32);
        }
        c.load_security();
        let w = Rc::downgrade(&c);
        glib::spawn_future_local(async move {
            let keys = gio::spawn_blocking(thurn_core::crypto::personal_key_addresses).await;
            if let (Some(c), Ok(keys)) = (w.upgrade(), keys) {
                *c.personal_keys.borrow_mut() = keys;
                c.update_security_visibility();
            }
        });
        c.update_toggle();
        c.show_attachments();
        *c.pristine.borrow_mut() = c.snapshot();

        let w = Rc::downgrade(&c);
        send.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.send();
            }
        });
        let w = Rc::downgrade(&c);
        template.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.save_template();
            }
        });
        let w = Rc::downgrade(&c);
        later.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.send_later_dialog();
            }
        });
        c.update_schedule_buttons();
        if let Some(at) = c.draft.borrow().send_at {
            c.say(&format!("Scheduled for {}", fmt_when(at)), false);
        }
        let w = Rc::downgrade(&c);
        save.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.postpone();
            }
        });
        let w = Rc::downgrade(&c);
        cancel.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.window.close();
            }
        });
        let w = Rc::downgrade(&c);
        attach.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.pick_files();
            }
        });
        let w = Rc::downgrade(&c);
        c.toggle.connect_clicked(move |_| {
            if let Some(c) = w.upgrade() {
                c.toggle_reply_all();
            }
        });
        let w = Rc::downgrade(&c);
        c.format.connect_selected_notify(move |d| {
            if let Some(c) = w.upgrade() {
                c.editor.set_rich(d.selected() == 1);
                c.richen_signature();
            }
        });
        let w = Rc::downgrade(&c);
        c.from.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() {
                c.on_from_changed();
            }
        });
        let w = Rc::downgrade(&c);
        c.from_other.connect_changed(move |_| {
            if let Some(c) = w.upgrade() { c.apply_sender_security(); }
        });
        let w = Rc::downgrade(&c);
        c.security.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() { c.security_changed(); }
        });
        let w = Rc::downgrade(&c);
        c.protocol.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() {
                c.security_changed();
            }
        });
        for e in [&c.to, &c.cc, &c.bcc] {
            c.completion.attach(e);
        }

        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let w = Rc::downgrade(&c);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(c), Ok(files)) = (w.upgrade(), value.get::<gdk::FileList>()) else { return false };
            let paths: Vec<PathBuf> = files.files().iter().filter_map(|f| f.path()).collect();
            c.add_files(paths);
            true
        });
        c.window.add_controller(drop);

        let w = Rc::downgrade(&c);
        *c.editor.on_attach.borrow_mut() = Some(Box::new(move |p| {
            let Some(c) = w.upgrade() else { return };
            match p {
                crate::richtext::Pasted::File(path) => c.add_files(vec![path]),
                crate::richtext::Pasted::Picture(mut name, content_type, data) => {
                    let kb = data.len().div_ceil(1024);
                    // Give pasted pictures distinct filenames.
                    let taken = |n: &str| c.draft.borrow().carried.iter().any(|x| x.name == n);
                    if taken(&name) {
                        let (stem, ext) = name.rsplit_once('.').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((name.clone(), String::new()));
                        name = (2..).map(|i| format!("{stem} {i}.{ext}")).find(|n| !taken(n)).unwrap_or(name);
                    }
                    c.draft.borrow_mut().carried.push(thurn_core::compose::Carried { name: name.clone(), content_type, data });
                    c.show_attachments();
                    c.say(&format!("attached {name} ({kb} KB)"), false);
                }
            }
        }));

        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(&c);
        keys.connect_key_pressed(move |_, key, _, mods| {
            if mods.intersects(crate::SHORTCUT) && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) {
                if let Some(c) = w.upgrade() {
                    c.send();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        c.window.add_controller(keys);

        let w = Rc::downgrade(&c);
        c.window.connect_close_request(move |win| {
            let Some(c) = w.upgrade() else { return glib::Propagation::Proceed };
            if c.state.get() != SendState::Editing {
                if c.state.get() == SendState::Unlocking {
                    c.say("Waiting for GnuPG. Cancel in the passphrase window to keep editing.", false);
                }
                return glib::Propagation::Stop;
            }
            if c.pristine.borrow().is_empty() || !c.modified() {
                c.forget();
                return glib::Propagation::Proceed;
            }
            c.state.set(SendState::Confirming);
            let ask = gtk::AlertDialog::builder()
                .message("Discard this message?")
                .detail("This draft is unsaved.")
                .buttons(["Keep Writing", "Save Draft", "Discard"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let w2 = Rc::downgrade(&c);
            ask.choose(Some(win), gio::Cancellable::NONE, move |res| {
                let Some(c) = w2.upgrade() else { return };
                c.state.set(SendState::Editing);
                let gui = c.gui.upgrade();
                match res {
                    Ok(1) => c.postpone(),
                    Ok(2) => {
                        c.done();
                        if let Some(g) = gui && g.quit_after_compose.replace(false) { g.request_quit(); }
                    }
                    _ => c.edit_again(),
                }
            });
            glib::Propagation::Stop
        });

        // Focus the body for replies and the recipient for new messages.
        if kind.is_some() {
            c.editor.view.grab_focus();
            let buf = c.editor.view.buffer();
            buf.place_cursor(&buf.start_iter());
        } else {
            c.to.grab_focus();
        }
        gui.composers.borrow_mut().push(c.clone());
        c.window.present();
        c
    }

    pub fn close(&self) {
        self.window.close();
    }

    fn forget(&self) {
        if let Some(g) = self.gui.upgrade() {
            g.composers.borrow_mut().retain(|x| !std::ptr::eq(x.as_ref(), self));
        }
    }

    fn snapshot(&self) -> String {
        let d = self.collect();
        format!("{}|{}|{}|{}|{}|{}|{:?}|{:?}", d.from, list(&d.to), list(&d.cc), list(&d.bcc), d.subject, d.body, d.security, (d.attachments, d.send_at, d.reply_to, d.priority))
    }

    fn modified(&self) -> bool {
        self.snapshot() != *self.pristine.borrow()
    }

    fn collect(&self) -> Draft {
        let mut d = self.draft.borrow().clone();
        d.to = parse_addrs(&self.to.text());
        d.cc = parse_addrs(&self.cc.text());
        d.bcc = parse_addrs(&self.bcc.text());
        d.subject = self.subject.text().trim().to_string();
        d.reply_to = parse_addrs(&self.reply_to.text());
        d.priority = match self.priority.selected() {
            1 => thurn_core::compose::Priority::High,
            2 => thurn_core::compose::Priority::Low,
            _ => thurn_core::compose::Priority::Normal,
        };
        d.from = self.sender();
        let mut body = self.editor.to_plain();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        d.body = body;
        d.html = self.editor.is_rich().then(|| self.editor.to_html());
        d.inline = if self.editor.is_rich() { self.editor.inline_parts() } else { vec![] };
        let recipients = d.recipients();
        d.security.resolve(&recipients);
        d
    }

    fn load_security(&self) {
        self.updating_security.set(true);
        let d = self.draft.borrow();
        let s = &d.security;
        self.security.set_selected(match (s.sign, s.encrypt, s.auto) {
            (_, _, true) => 3,
            (true, true, _) => 2,
            (true, false, _) => 1,
            (false, true, _) => 4,
            _ => 0,
        });
        self.protocol.set_selected(if s.protocol == Protocol::Smime { 1 } else { 0 });
        drop(d);
        self.updating_security.set(false);
        self.update_security_visibility();
    }

    fn on_from_changed(&self) {
        let other = self.from.selected() as usize == self.identities.len();
        self.from_other.set_visible(other);
        if other {
            if self.from_other.text().is_empty() {
                let addr = self.draft.borrow().from.to_string();
                self.from_other.set_text(&addr);
            }
            self.apply_sender_security();
            self.from_other.grab_focus();
            return;
        }
        let Some((acct, addr)) = self.identities.get(self.from.selected() as usize).cloned() else { return };
        let Some(g) = self.gui.upgrade() else { return };
        let mut d = self.draft.borrow_mut();
        // Replace the previous identity's signature when switching senders.
        let old = thurn_core::compose::signature_block(&g.cfg(), &d.account, &d.from.email);
        let new = thurn_core::compose::signature_block(&g.cfg(), &acct, &addr.email);
        if old != new {
            swap_signature(&self.editor.view.buffer(), &old, &new);
        }
        d.account = acct.clone();
        d.from = addr.clone();
        drop(d);
        self.richen_signature();
        self.apply_sender_security();
    }

    /// Substitute the formatted signature in rich-text drafts.
    fn richen_signature(&self) {
        if !self.editor.is_rich() {
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        let d = self.draft.borrow();
        let cfg = g.cfg();
        let Some(id) = cfg.account(&d.account).ok().and_then(|a| a.identity(&d.from.email)) else { return };
        let Some((plain, Some(html))) = g.cfg().signature_for(id) else { return };
        let html = html.as_str();
        let buf = self.editor.view.buffer();
        let plain = plain.trim_end();
        if let Some((mut a, mut z)) = buf.start_iter().forward_search(&format!("-- \n{plain}"), gtk::TextSearchFlags::TEXT_ONLY, None) {
            a.forward_chars(3);  // Preserve the trailing space in the standard signature separator.
            buf.delete(&mut a, &mut z);
            buf.insert(&mut a, "\n");
            self.editor.insert_html(&mut a, html);
        }
    }

    fn sender(&self) -> Addr {
        if self.from.selected() as usize == self.identities.len()
            && let Some(addr) = parse_addrs(&self.from_other.text()).into_iter().next()
        {
            return addr;
        }
        self.draft.borrow().from.clone()
    }

    fn update_security_visibility(&self) {
        let Some(gui) = self.gui.upgrade() else { return };
        let addr = self.sender();
        let draft = self.draft.borrow();
        let cfg = gui.cfg();
        let id = cfg.account(&draft.account).ok().and_then(|a| a.identity(&addr.email));
        let configured = id.is_some_and(|i| i.sign || i.encrypt != thurn_core::crypto::EncryptPolicy::Never
            || i.pgp_key.is_some() || i.smime_key.is_some());
        let policy = &draft.security;
        self.security_row.set_visible(configured || policy.sign || policy.encrypt || policy.auto
            || self.personal_keys.borrow().contains(&addr.email.to_ascii_lowercase()));
    }

    fn apply_sender_security(&self) {
        let Some(gui) = self.gui.upgrade() else { return };
        let addr = self.sender();
        let mut draft = self.draft.borrow_mut();
        let cfg = gui.cfg();
        let id = cfg.account(&draft.account).ok().and_then(|a| a.identity(&addr.email));
        if draft.message_security {
            draft.security.key = id.and_then(|i| i.key_for(draft.security.protocol));
        } else {
            draft.security = id.map(|i| i.security()).unwrap_or_default();
        }
        drop(draft);
        self.load_security();
    }

    fn security_changed(&self) {
        if self.updating_security.get() { return; }
        let Some(gui) = self.gui.upgrade() else { return };
        let addr = self.sender();
        let mut draft = self.draft.borrow_mut();
        let cfg = gui.cfg();
        let id = cfg.account(&draft.account).ok().and_then(|a| a.identity(&addr.email));
        draft.message_security = true;
        let sec = &mut draft.security;
        sec.protocol = if self.protocol.selected() == 1 { Protocol::Smime } else { Protocol::Pgp };
        sec.key = id.and_then(|i| i.key_for(sec.protocol));
        (sec.sign, sec.encrypt, sec.auto) = match self.security.selected() {
            1 => (true, false, false),
            2 => (true, true, false),
            3 => (sec.sign, false, true),
            4 => (false, true, false),
            _ => (false, false, false),
        };
        drop(draft);
        self.update_security_visibility();
    }

    fn update_toggle(&self) {
        self.toggle.set_label(if self.kind.get() == Some(ReplyKind::All) { "⇄ Reply to Sender Only" } else { "⇄ Reply All" });
    }

    /// Reply ⇄ Reply all: only To and Cc change.
    fn toggle_reply_all(&self) {
        let (Some(kind), Some(original), Some(g)) = (self.kind.get(), &self.original, self.gui.upgrade()) else { return };
        let other = if kind == ReplyKind::All { ReplyKind::Sender } else { ReplyKind::All };
        match Draft::reply(&g.cfg(), &original.account, original.folder_role.as_deref(), &original.raw, other) {
            Ok(d) => {
                self.to.set_text(&list(&d.to));
                self.cc.set_text(&list(&d.cc));
                self.kind.set(Some(other));
                self.update_toggle();
                self.window.set_title(Some(if other == ReplyKind::All { "Reply All — thurn" } else { "Reply — thurn" }));
            }
            Err(e) => self.say(&format!("{e:#}"), true),
        }
    }

    pub(crate) fn say(&self, text: &str, error: bool) {
        self.message.set_text(text);
        if error {
            self.message.add_css_class("error");
        } else {
            self.message.remove_css_class("error");
        }
    }


    fn pick_files(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder().title("Attach Files").modal(true).build();
        let w = Rc::downgrade(self);
        dialog.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let (Some(c), Ok(files)) = (w.upgrade(), res) else { return };
            let paths: Vec<PathBuf> = (0..files.n_items())
                .filter_map(|i| files.item(i).and_downcast::<gio::File>())
                .filter_map(|f| f.path())
                .collect();
            c.add_files(paths);
        });
    }

    fn add_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        let mut added = 0;
        for p in paths {
            if p.is_file() {
                self.draft.borrow_mut().attachments.push(p);
                added += 1;
            } else {
                self.say(&format!("not a file: {}", p.display()), true);
            }
        }
        if added > 0 {
            self.show_attachments();
        }
    }

    fn show_attachments(self: &Rc<Self>) {
        while let Some(ch) = self.attach_box.first_child() {
            self.attach_box.remove(&ch);
        }
        let d = self.draft.borrow();
        let mut items: Vec<(String, Option<u64>, Option<usize>, Option<usize>)> = d
            .attachments
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let size = std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len());
                (p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), size, Some(i), None)
            })
            .collect();
        items.extend(d.carried.iter().enumerate().map(|(i, c)| (c.name.clone(), Some(c.data.len() as u64), None, Some(i))));
        self.attach_box.set_visible(!items.is_empty());
        for (name, size, file_i, carried_i) in items {
            let tile = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            tile.add_css_class("attachment");
            let ctype = gio::content_type_guess(Some(&name), None).0;
            tile.append(&gtk::Image::from_gicon(&gio::content_type_get_icon(&ctype)));
            let size = match size {
                Some(size) => {
                    let kb = size.div_ceil(1024);
                    if kb >= 1024 { format!("{:.1} MB", kb as f64 / 1024.0) } else { format!("{kb} KB") }
                }
                None => {
                    tile.add_css_class("error");
                    tile.set_tooltip_text(Some("The file is missing. Attach it again or remove it before sending."));
                    "missing".into()
                }
            };
            tile.append(&gtk::Label::new(Some(&format!("{name}\n{size}"))));
            let remove = gtk::Button::from_icon_name("window-close-symbolic");
            remove.add_css_class("flat");
            remove.set_tooltip_text(Some("Remove"));
            let w = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                let Some(c) = w.upgrade() else { return };
                {
                    let mut d = c.draft.borrow_mut();
                    if let Some(i) = file_i {
                        d.attachments.remove(i);
                    }
                    if let Some(i) = carried_i {
                        d.carried.remove(i);
                    }
                }
                c.show_attachments();
            });
            tile.append(&remove);
            self.attach_box.append(&tile);
        }
    }



    fn edit_again(&self) {
        self.state.set(SendState::Editing);
        self.window.set_sensitive(true);
        self.window.present();
        if let Some(g) = self.gui.upgrade() {
            g.quit_after_compose.set(false);
            g.restart_requested.set(false);
            g.archive_request.take();
        }
    }

    fn send(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let d = self.collect();
        if let Err(e) = d.check() {
            return self.say(&format!("Cannot send: {e:#}"), true);
        }
        let Some(word) = d.forgotten_attachment() else { return self.unlock_then_queue(d) };
        self.state.set(SendState::Confirming);
        let ask = gtk::AlertDialog::builder()
            .message("Send without an attachment?")
            .detail(format!("Your message says “{word}”, but nothing is attached."))
            .buttons(["Cancel", "Attach…", "Send Anyway"])
            .cancel_button(0).default_button(1).modal(true).build();
        let c = self.clone();
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| match r {
            Ok(2) => c.unlock_then_queue(d),
            Ok(1) => { c.edit_again(); c.pick_files(); }
            _ => c.edit_again(),
        });
    }

    // Keep the validated snapshot through both asynchronous steps. Even a
    // pending clipboard or file picker callback must not change what is sent.
    fn unlock_then_queue(self: &Rc<Self>, d: Draft) {
        self.window.set_sensitive(false);
        #[cfg(test)]
        let fake = UNLOCK.take();
        let unlock = thurn_core::crypto::needs_unlock(&d.security, &d.from.email);
        #[cfg(test)]
        let unlock = unlock || fake.is_some();
        if !unlock {
            return self.enqueue(d);
        }
        self.state.set(SendState::Unlocking);
        self.say("Signing: GnuPG is asking for your passphrase…", false);
        let c = self.clone();
        glib::spawn_future_local(async move {
            let (sec, from) = (d.security.clone(), d.from.email.clone());
            let result = gio::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(rx) = fake { return rx.recv().ok(); }
                Some(thurn_core::crypto::unlock(&sec, &from).map_err(|e| format!("{e:#}")))
            }).await.ok().flatten();
            let error = match result {
                Some(Ok(())) => return c.enqueue(d),
                Some(Err(e)) => e,
                None => "Signing stopped before it finished.".to_owned(),
            };
            c.edit_again();
            c.say(&error, true);
        });
    }

    fn enqueue(self: &Rc<Self>, d: Draft) {
        let Some(g) = self.gui.upgrade() else { return };
        self.state.set(SendState::Queued);
        self.window.set_visible(false);
        if !g.queue_send(d, self.clone()) { log::error!("Composer already has a pending send"); }
    }

    /// Tests: put a picture in the text and build the message.
    pub fn demo_inline(&self, png: &std::path::Path) -> Option<Vec<u8>> {
        let f = gio::File::for_path(png);
        let t = gdk::Texture::from_file(&f).ok()?;
        let buf = self.editor.view.buffer();
        buf.place_cursor(&buf.start_iter());
        self.editor.insert_image(t, "image/png", std::fs::read(png).ok()?);
        let mut d = self.collect();
        d.to = parse_addrs("ann@x.example");
        d.build_unchecked().ok().map(|b| b.message)
    }

    /// Restore the hidden editor when a pending send is undone.
    pub fn reopen(&self) {
        self.edit_again();
        self.say("Not sent. Change what you like and send again.", false);
    }

    /// Close the editor without a discard prompt after confirmed delivery.
    pub fn done(&self) {
        *self.pristine.borrow_mut() = String::new();
        self.window.close();
    }

    fn update_schedule_buttons(&self) {
        let scheduled = self.draft.borrow().send_at.is_some();
        self.send_button.set_label(if scheduled { "Send Now" } else { "Send" });
        self.schedule_button.set_label(if scheduled { "Change Schedule…" } else { "Send Later…" });
    }

    /// Send Later…: a few usual times, or a day and time of your own.
    fn send_later_dialog(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        use jiff::{Timestamp, ToSpan, civil::Weekday};
        use thurn_core::calendar::Tz;
        let dlg = gtk::Window::builder().title("Send Later").transient_for(&self.window).modal(true).resizable(false).build();
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(12);
        b.set_margin_end(12);
        b.set_margin_top(12);
        b.set_margin_bottom(12);
        let now = jiff::Zoned::now();
        let at = |days: i64, hour| {
            Tz::LOCAL.strict((now.date() + days.days()).at(hour, 0, 0, 0)).map(|t| t.as_second())
        };
        let monday = (1i64..=7).find(|n| (now.date() + n.days()).weekday() == Weekday::Monday).unwrap();
        let mut presets: Vec<(String, Option<i64>)> = vec![("In 1 hour".into(), Some(now.timestamp().as_second() + 3600))];
        if now.hour() < 17 {
            presets.push(("This evening, 18:00".into(), at(0, 18)));
        }
        presets.push(("Tomorrow morning, 08:00".into(), at(1, 8)));
        presets.push(("Tomorrow afternoon, 13:00".into(), at(1, 13)));
        presets.push(("Monday morning, 08:00".into(), at(monday, 8)));
        for (label, t) in presets {
            let Some(t) = t else { continue };
            let btn = gtk::Button::with_label(&format!("{label}   ({})", fmt_when(t)));
            btn.set_halign(gtk::Align::Fill);
            if let Some(l) = btn.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            let (w, d) = (Rc::downgrade(self), dlg.clone());
            btn.connect_clicked(move |_| {
                if let Some(c) = w.upgrade() {
                    d.close();
                    c.schedule(t);
                }
            });
            b.append(&btn);
        }
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let cal = gtk::Calendar::new();
        b.append(&cal);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&gtk::Label::new(Some("at")));
        let hour = gtk::SpinButton::with_range(0.0, 23.0, 1.0);
        let minute = gtk::SpinButton::with_range(0.0, 55.0, 5.0);
        hour.set_value(f64::from((now.hour() + 1) % 24));
        minute.set_value(0.0);
        for s in [&hour, &minute] {
            s.set_wrap(true);
            s.connect_output(|s| {
                s.set_text(&format!("{:02}", s.value() as u32));
                glib::Propagation::Stop
            });
        }
        row.append(&hour);
        row.append(&gtk::Label::new(Some(":")));
        row.append(&minute);
        let go = gtk::Button::with_label("Send Then");
        go.add_css_class("suggested-action");
        go.set_hexpand(true);
        go.set_halign(gtk::Align::End);
        row.append(&go);
        b.append(&row);
        let note = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["dim"]).build();
        note.set_text("The message stays in Drafts until the scheduled time. If thurn is closed, delivery starts the next time thurn or thurn-cli sync runs.");
        note.set_max_width_chars(48);
        b.append(&note);
        let (w, d, c2, h2, m2, n2) = (Rc::downgrade(self), dlg.clone(), cal.clone(), hour.clone(), minute.clone(), note.clone());
        go.connect_clicked(move |_| {
            let Some(c) = w.upgrade() else { return };
            let day = c2.date();
            let t = crate::calendar::selected_date(&day)
                .and_then(|d| Tz::LOCAL.strict(d.at(h2.value() as i8, m2.value() as i8, 0, 0)));
            match t {
                Some(t) if t > Timestamp::now() => {
                    d.close();
                    c.schedule(t.as_second());
                }
                None => n2.set_text("That local time does not exist."),
                _ => n2.set_text("That time has already passed."),
            }
        });
        if let Some(cur) = self.draft.borrow().send_at {
            let un = gtk::Button::with_label(&format!("Don't Send Later (now {})", fmt_when(cur)));
            let (w, d) = (Rc::downgrade(self), dlg.clone());
            un.connect_clicked(move |_| {
                if let Some(c) = w.upgrade() {
                    c.draft.borrow_mut().send_at = None;
                    c.update_schedule_buttons();
                    c.say("Not scheduled. Send it now, or Save Draft to keep it.", false);
                    d.close();
                }
            });
            b.append(&un);
        }
        dlg.set_child(Some(&b));
        dlg.present();
    }

    /// Keep the message in Drafts, to be sent at `at`.
    fn schedule(self: &Rc<Self>, at: i64) {
        if self.state.get() != SendState::Editing { return; }
        let mut d = self.collect();
        if let Err(e) = d.check() {
            self.say(&format!("Cannot send it later: {e:#}"), true);
            return;
        }
        d.send_at = Some(at);
        self.submit(d, thurn_core::send::ComposeAction::Schedule);
    }

    /// Create Templates if necessary and keep the draft open after saving a template.
    fn save_template(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let d = self.collect();
        match thurn_core::send::save_template(&g.store, &d) {
            Ok(Some(_)) => {
                g.engine.sync_now();
                self.say("Template saved.", false);
            }
            Ok(None) => {
                // Create a missing Templates folder alongside Drafts before saving.
                let parent = g
                    .store
                    .special_folder(&d.account, "drafts")
                    .ok()
                    .flatten()
                    .and_then(|(_, n)| n.rsplit_once(['/', '.']).map(|(p, _)| p.to_string()));
                g.engine.send(&d.account, thurn_core::sync::Cmd::Folder(thurn_core::actions::FolderOp::Create { parent, name: "Templates".into() }));
                self.say("Making a Templates folder…", false);
                let (w, tries) = (Rc::downgrade(self), Rc::new(Cell::new(0)));
                glib::timeout_add_local(std::time::Duration::from_millis(700), move || {
                    let (Some(c), Some(g)) = (w.upgrade(), w.upgrade().and_then(|c| c.gui.upgrade())) else { return glib::ControlFlow::Break };
                    tries.set(tries.get() + 1);
                    if let Ok(Some(_)) = g.store.special_folder(&d.account, "templates") {
                        match thurn_core::send::save_template(&g.store, &d) {
                            Ok(Some(_)) => c.say("Saved as a template in the new Templates folder.", false),
                            Ok(None) => c.say("No Templates folder to save in.", true),
                            Err(e) => c.say(&format!("Not saved: {e:#}"), true),
                        }
                        g.engine.sync_now();
                        return glib::ControlFlow::Break;
                    }
                    if tries.get() > 40 {
                        c.say("Create a Templates folder under Folder → New Folder, then save again.", true);
                        return glib::ControlFlow::Break;
                    }
                    glib::ControlFlow::Continue
                });
            }
            Err(e) => self.say(&format!("Not saved: {e:#}"), true),
        }
    }

    fn postpone(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        self.submit(self.collect(), thurn_core::send::ComposeAction::Save);
    }

    pub fn busy(&self) -> bool { matches!(self.state.get(), SendState::Unlocking | SendState::Submitting) }

    pub fn submit(self: &Rc<Self>, draft: Draft, action: thurn_core::send::ComposeAction) {
        let Some(g) = self.gui.upgrade() else { return };
        let sending = matches!(action, thurn_core::send::ComposeAction::Send);
        if self.state.get() != (if sending { SendState::Queued } else { SendState::Editing }) { return; }
        if sending && !g.connectivity.network.online() {
            self.edit_again();
            self.say("Offline · Save this draft or use Send Later", false);
            return;
        }
        self.state.set(SendState::Submitting);
        self.window.set_sensitive(false);
        self.say("Working…", false);
        #[cfg(test)]
        let result = SUBMIT.take().unwrap_or_else(|| g.engine.compose(draft, action));
        #[cfg(not(test))]
        let result = g.engine.compose(draft, action);
        let editor = self.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            let outcome = match result.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => Err("The mail engine stopped before confirming the operation.".into()),
            };
            match outcome {
                Ok(message) => {
                    editor.state.set(SendState::Editing);
                    g.set_status(&message, false);
                    editor.done();
                    if g.quit_after_compose.replace(false) { g.request_quit(); }
                }
                Err(error) => {
                    editor.edit_again();
                    editor.say(&error, true);
                    g.set_status(&error, true);
                }
            }
            glib::ControlFlow::Break
        });
    }
}

/// A button by its label anywhere inside a widget (tests and demos).
pub fn find_button(w: &gtk::Widget, label: &str) -> Option<gtk::Button> {
    if let Some(b) = w.downcast_ref::<gtk::Button>()
        && b.label().as_deref() == Some(label)
    {
        return Some(b.clone());
    }
    let mut c = w.first_child();
    while let Some(x) = c {
        if let Some(b) = find_button(&x, label) {
            return Some(b);
        }
        c = x.next_sibling();
    }
    None
}

/// "Wed 3 Dec 08:00" for a send-later time.
pub fn fmt_when(t: i64) -> String {
    thurn_core::format_local(t, "%a %-d %b %H:%M")
}

/// Replace the old identity's signature. If absent, insert the new signature between the new text
/// and the quote.
fn swap_signature(buf: &gtk::TextBuffer, old: &str, new: &str) {
    if !old.is_empty()
        && let Some((mut a, mut b)) = buf.start_iter().forward_search(old, gtk::TextSearchFlags::TEXT_ONLY, None)
    {
        buf.delete(&mut a, &mut b);
        buf.insert(&mut a, new);
        return;
    }
    if new.is_empty() {
        return;
    }
    let text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
    let lead = text.len() - text.trim_start_matches('\n').len();
    let mut at = buf.iter_at_offset(text[..lead].chars().count() as i32);
    let rest_empty = text[lead..].is_empty();
    let insert = if lead >= 2 { format!("{new}\n{}", if rest_empty { "" } else { "\n" }) } else { format!("\n\n{new}\n\n") };
    buf.insert(&mut at, &insert);
}

/// Every concrete identity of every account (patterns only as the address in use).
fn identities(cfg: &thurn_core::config::Config, draft: &Draft) -> Vec<(String, Addr)> {
    let mut v: Vec<(String, Addr)> = vec![];
    for a in cfg.mail_accounts() {
        for id in &a.identities {
            if !id.address.contains('*') {
                v.push((a.name.clone(), Addr { name: id.name.clone(), email: id.address.clone() }));
            }
        }
    }
    if !v.iter().any(|(acct, a)| acct == &draft.account && a.email.eq_ignore_ascii_case(&draft.from.email)) {
        v.insert(0, (draft.account.clone(), draft.from.clone()));
    }
    v
}

/// Render a window to a PNG (development screenshots).
pub fn snapshot(w: &impl IsA<gtk::Widget>, path: &std::path::Path) {
    let w = w.as_ref();
    let paintable = gtk::WidgetPaintable::new(Some(w));
    let snap = gtk::Snapshot::new();
    paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
    let saved = snap.to_node().and_then(|node| w.native().and_then(|n| n.renderer()).map(|r| r.render_texture(&node, None))).map(|t| t.save_to_png(path));
    eprintln!("{} {}", if matches!(saved, Some(Ok(()))) { "screenshot:" } else { "screenshot failed:" }, path.display());
}

/// Exercise a real SMTP reply and capture screenshots. Run with a test account.
pub fn demo(gui: &Rc<Gui>, dir: std::path::PathBuf) {
    use std::time::Duration;
    let steps: Vec<crate::DemoStep> = vec![
        (1500, Box::new(|g, _| {
            if g.list.selected().is_none() {
                g.list.selection.select_item(0, true);
            }
            g.start_compose("reply");
        })),
        (1200, Box::new(|g, d| {
            let c = g.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-1-reply.png"));
            c.cc.grab_focus();
            c.cc.set_text("ali");
            let n = g.contacts.get().map(|v| v.len());
            let m: Vec<String> = g.contacts.get().map(|v| thurn_core::contacts::complete(&v, "ali", 8).iter().map(|x| x.email.clone()).collect()).unwrap_or_default();
            eprintln!("demo: contacts {n:?}, 'ali' -> {m:?}, suggestions shown {}", c.completion.is_visible());
        })),
        (900, Box::new(|g, d| {
            let c = g.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-2-suggest.png"));
            c.completion.accept(0);
            let file = d.join("notes.txt");
            let _ = std::fs::write(&file, "attached from the demo\n");
            c.add_files(vec![file]);
            let buf = c.editor.view.buffer();
            buf.insert(&mut buf.start_iter(), "Thanks — written in the GUI demo.\n");
            c.security.set_selected(0);
        })),
        (900, Box::new(|g, d| {
            let c = g.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-3-filled.png"));
            c.send();
        })),
        (1200, Box::new(|g, d| snapshot(&g.window, &d.join("main-4-undo.png")))),
        (11000, Box::new(|g, d| snapshot(&g.window, &d.join("main-5-sent.png")))),
        // Exercise Undo with a separate submission.
        (500, Box::new(|g, _| g.start_compose("compose"))),
        (800, Box::new(|g, _| {
            let c = g.composers.borrow().last().cloned().unwrap();
            c.to.set_text("undo-test@example.com");
            c.subject.set_text("must not be sent");
            c.send();
        })),
        (1500, Box::new(|g, _| g.undo_send())),
        (800, Box::new(|g, d| {
            let open = g.composers.borrow().len();
            let subject = g.composers.borrow().last().map(|c| c.subject.text().to_string()).unwrap_or_default();
            eprintln!("demo: after undo {open} compose window open ({subject:?}), {} waiting", g.pending.borrow().len());
            let last = g.composers.borrow().last().cloned();  // Release the borrow before closing invokes window callbacks.
            if let Some(c) = last {
                snapshot(&c.window, &d.join("compose-6-undone.png"));
                *c.pristine.borrow_mut() = String::new();
                c.window.close();
            }
        })),
        (11000, Box::new(|g, _| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let (g, d) = (Rc::downgrade(gui), dir.clone());
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g, &d);
            }
        });
    }
}

/// --demo-rich DIR: a rich-text message (bold, italic, list, link, quote) sent
/// through the real code, with a screenshot (development; use a test home).
pub fn demo_rich(gui: &Rc<Gui>, dir: std::path::PathBuf) {
    use std::time::Duration;
    let steps: Vec<crate::DemoStep> = vec![
        (1500, Box::new(|g, _| g.start_compose("compose"))),
        (1000, Box::new(|g, _| {
            let c = g.composers.borrow().last().cloned().unwrap();
            c.to.set_text("rich@example.com");
            c.subject.set_text("rich text test");
            c.format.set_selected(1);
            let e = &c.editor;
            let buf = e.view.buffer();
            buf.set_text("");
            let mut end = buf.end_iter();
            buf.insert(&mut end, "Hello ");
            buf.insert_with_tags_by_name(&mut end, "bold", &["b"]);
            buf.insert(&mut end, " and ");
            buf.insert_with_tags_by_name(&mut end, "italic", &["i"]);
            buf.insert(&mut end, " text.\nFirst point\nSecond point\nquoted line\nsee the site");
            buf.select_range(&buf.iter_at_line(1).unwrap(), &buf.iter_at_line(2).unwrap());
            e.list(false);
            buf.place_cursor(&buf.iter_at_line(3).unwrap());
            e.toggle_quote();
            let mut a = buf.iter_at_line(4).unwrap();
            a.forward_chars(8);
            let mut b = a;
            b.forward_chars(4);
            let tag = gtk::TextTag::builder().name("link:https://example.org/").build();
            buf.tag_table().add(&tag);
            buf.apply_tag(&tag, &a, &b);
        })),
        (800, Box::new(|g, d| {
            let c = g.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("rich-1.png"));
            eprintln!("demo: html = {}", c.editor.to_html());
            eprintln!("demo: plain = {:?}", c.editor.to_plain());
            c.send();
        })),
        (11500, Box::new(|g, _| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let (g, d) = (Rc::downgrade(gui), dir.clone());
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g, &d);
            }
        });
    }
}

/// --demo-quote: reply with a selection, then quote levels (development).
pub fn demo_quote(gui: &Rc<Gui>) {
    use std::time::Duration;
    let steps: Vec<(u64, crate::GuiAction)> = vec![
        (1500, Box::new(|g| {
            g.list.selection.select_item(0, true);
        })),
        (700, Box::new(|g| {
            let buf = g.preview.text.buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
            if let Some(at) = text.find("invited") {
                let a = buf.iter_at_offset(text[..at].chars().count() as i32);
                let b = buf.iter_at_offset((text[..at].chars().count() + 7) as i32);
                buf.select_range(&a, &b);
            }
            g.start_compose("reply");
        })),
        (900, Box::new(|g| {
            let c = g.composers.borrow().last().cloned().unwrap();
            eprintln!("demo: rich = {}, reply body = {:?}", c.editor.is_rich(), c.editor.to_plain());
            let buf = c.editor.view.buffer();
            buf.insert(&mut buf.start_iter(), "My answer");
            buf.place_cursor(&buf.start_iter());
            c.editor.quote_level(true);
            c.editor.quote_level(true);
            c.editor.quote_level(false);
            let first = c.editor.to_plain().lines().next().unwrap_or_default().to_string();
            eprintln!("demo: after up, up, down: {first:?}");
            *c.pristine.borrow_mut() = String::new();
            c.window.close();
        })),
        (500, Box::new(|g| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g);
            }
        });
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn unlock_queues_one_validated_draft() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    use std::sync::mpsc::channel;
    let (_app, g, _db, _, _) = test_mailboxes()?;
    g.open_mailto("mailto:test@example.org?subject=Original");
    let c = g.composers.borrow().last().unwrap().clone();
    let (tx, rx) = channel();
    UNLOCK.set(Some(rx));
    c.send();
    assert_eq!(c.state.get(), SendState::Unlocking);
    c.send_button.emit_clicked();
    c.send();
    c.postpone();
    c.close();
    assert!(c.busy() && !c.window.is_sensitive());
    c.to.set_text("other@example.org");
    tx.send(Ok(()))?;
    wait(|| c.state.get() == SendState::Queued);
    assert_eq!(g.pending.borrow()[0].draft.to[0].email, "test@example.org");
    assert!(!g.queue_send(c.collect(), c.clone()));
    assert_eq!(g.pending.borrow().len(), 1);
    g.undo_send();
    assert!(c.window.is_visible() && c.window.is_sensitive());

    for cancel in [true, false] {
        let (tx, rx) = channel();
        UNLOCK.set(Some(rx));
        c.send();
        g.request_quit();
        assert!(g.quit_after_compose.get());
        if cancel { tx.send(Err("Canceled".into()))?; }
        drop(tx);
        wait(|| c.state.get() == SendState::Editing);
        assert!(c.message.text().contains(if cancel { "Canceled" } else { "stopped" }));
        assert!(!g.quit_after_compose.get() && g.pending.borrow().is_empty());
    }

    c.editor.view.buffer().set_text("See the attached file.");
    c.send();
    c.send();
    assert_eq!(c.state.get(), SendState::Confirming);
    click_dialog("Cancel");
    wait(|| c.state.get() == SendState::Editing);
    c.send();
    click_dialog("Send Anyway");
    wait(|| c.state.get() == SendState::Queued);
    g.connectivity.network.set_online(false);
    g.flush_sends(true);
    assert_eq!(c.state.get(), SendState::Editing);
    assert!(c.window.is_visible() && c.window.is_sensitive());

    c.editor.view.buffer().set_text("Hello");
    g.connectivity.network.set_online(true);
    for save in [false, true] {
        let (tx, rx) = channel();
        SUBMIT.set(Some(rx));
        if save { c.postpone() } else { c.send(); g.flush_sends(true); }
        assert_eq!(c.state.get(), SendState::Submitting);
        c.send();
        if save { tx.send(Err("Failed".into()))?; }
        drop(tx);
        wait(|| c.state.get() == SendState::Editing);
        assert!(g.pending.borrow().is_empty() && c.window.is_sensitive());
    }
    Ok(())
}
