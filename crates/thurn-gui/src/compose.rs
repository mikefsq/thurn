//! Compose mail from any configured identity. Supports address completion, message
//! security, attached or dropped files, drafts, and delayed sending with undo.

mod quote;
mod recovery;
mod storage;
mod share_blocks;
use crate::Gui;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use thurn_core::compose::{Addr, Draft, OriginalMessage, ReplyKind, parse_addrs};
use thurn_core::crypto::Protocol;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendState { Editing, Preparing, Confirming, Unlocking, Queued, Submitting }

#[cfg(test)]
thread_local! {
    static UNLOCK: RefCell<Option<std::sync::mpsc::Receiver<Result<(), String>>>> = const { RefCell::new(None) };
    static SUBMITTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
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
    storage_btn: gtk::MenuButton,
    storage_override: RefCell<Option<String>>,
    changing_sender: Cell<bool>,
    editor: Rc<crate::richtext::RichEditor>,
    format: gtk::DropDown,
    quote: RefCell<Option<quote::Quote>>,
    message: gtk::Label,
    toggle: gtk::Button,
    audience: gtk::Label,
    pristine: RefCell<String>,
    recovery: recovery::Autosave,
    state: Cell<SendState>,
    /// Address suggestions for To, Cc and Bcc.
    completion: Rc<crate::complete::AddressCompletion>,
}

impl Drop for Compose {
    fn drop(&mut self) {
        let gui = self.gui.clone();
        // Run after the editor fields and callbacks are dropped. A canceled close,
        // pending send/undo or other remaining owner must not trigger cleanup yet.
        glib::idle_add_local_once(move || {
            if let Some(gui) = gui.upgrade() {
                gui.engine.composer_closed();
            }
        });
    }
}

const SECURITY: [&str; 5] = ["Not signed or encrypted", "Signed", "Signed and encrypted", "Encrypted when every recipient has a key", "Encrypted"];

fn list(v: &[Addr]) -> String {
    v.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ")
}

fn labelled(grid: &gtk::Grid, row: i32, label: &str, w: &impl IsA<gtk::Widget>) -> gtk::Label {
    let l = crate::adaptive::caption(label, w);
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

struct Headers {
    grid: gtk::Grid,
    extras: gtk::Box,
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
    sec_row: gtk::Box,
    protocol: gtk::DropDown,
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

    fn build_headers(gui: &Rc<Gui>, draft: &Draft) -> Headers {
        let identities = identities(&gui.cfg(), draft);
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
        let to_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        to_row.append(&to);
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(12).margin_start(12).margin_end(12).margin_top(8).margin_bottom(8).build();
        labelled(&grid, 0, "From", &from_row);
        labelled(&grid, 1, "To", &to_row);
        for (row, name, field) in [(2, "Cc", &cc), (3, "Bcc", &bcc), (4, "Reply-To", &reply_to)] {
            let label = labelled(&grid, row, name, field);
            let check = optional_header(gui, if row < 4 { &to_row } else { &headers }, &label, field, !field.text().is_empty());
            field.connect_changed(move |field| header_populated(&check, !field.text().is_empty()));
        }
        labelled(&grid, 5, "Subject", &subject);
        let sec_label = labelled(&grid, 6, "Security", &sec_row);
        sec_row.bind_property("visible", &sec_label, "visible").sync_create().build();
        let label = labelled(&grid, 7, "Priority", &priority);
        let check = optional_header(gui, &headers, &label, &priority, priority.selected() != 0);
        priority.connect_selected_notify(move |priority| header_populated(&check, priority.selected() != 0));
        Headers { grid, extras: headers, identities, from, from_other, to, cc, bcc, subject, reply_to, priority, security, protocol, sec_row }
    }

    fn build_editor(gui: &Rc<Gui>, draft: &Draft, source: Option<Box<thurn_core::compose::RichQuote>>, reply: bool) -> (Rc<crate::richtext::RichEditor>, gtk::DropDown, Option<quote::Quote>) {
        let editor = crate::richtext::RichEditor::new();
        let cfg = gui.cfg();
        crate::spell::attach(&editor.view, &gui.paths.data_dir, cfg.compose.spell.as_deref());
        let rich = quote::start_rich(&cfg.compose, draft);
        editor.bar.set_visible(false);
        editor.view.add_css_class("body");
        let quote = if let Some(h) = &draft.html {
            editor.set_rich(true);
            editor.load_html(h, &draft.inline);
            None
        } else {
            editor.load_plain(&draft.body);
            let mut quote = source.and_then(|q| quote::Quote::track(&editor, q, reply));
            quote::switch(&editor, &mut quote, rich);
            quote
        };
        let format = gtk::DropDown::from_strings(&["Plain Text", "Rich Text"]);
        format.set_selected(if rich { 1 } else { 0 });
        format.set_tooltip_text(Some("Rich text is sent as HTML with a plain-text version"));
        (editor, format, quote)
    }

    fn weak(self: &Rc<Self>) -> Weak<Self> { Rc::downgrade(self) }

    pub fn open(gui: &Rc<Gui>, draft: Draft, response: Option<quote::Response>, kind: Option<ReplyKind>) -> Rc<Compose> {
        let (original, source) = match response {
            Some(r) => (Some(r.original), r.quote),
            None => (None, None),
        };
        let window = gtk::Window::builder().default_width(900).default_height(720).build();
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
        for b in [&send, &later, &save, &cancel] {
            bar.append(b);
        }
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        bar.append(&attach);
        let storage_btn = gtk::MenuButton::builder().label("Share File…").build();
        bar.append(&storage_btn);
        bar.append(&toggle);

        let Headers { grid, extras, identities, from, from_other, to, cc, bcc, subject, reply_to, priority, security, protocol, sec_row } = Self::build_headers(gui, &draft);
        let (editor, format, quote) = Self::build_editor(gui, &draft, source, kind.is_some());
        let attach_box = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).max_children_per_line(6).css_classes(["attachments"]).build();
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        bar.append(&format);
        let message = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["statusbar"]).build();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        template.add_css_class("flat");
        template.connect_clicked(|b| {
            if let Some(pop) = b.ancestor(gtk::Popover::static_type()).and_downcast::<gtk::Popover>() { pop.popdown(); }
        });
        extras.prepend(&template);
        root.append(&crate::adaptive::toolbar_with_menu(&bar, &[(&later, ""), (&cancel, ""), (&toggle, "")], Some(&extras)));
        root.append(&grid);
        let audience = gtk::Label::builder().xalign(0.0).margin_start(12).margin_bottom(6).css_classes(["caption"]).visible(false).build();
        root.append(&audience);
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
            storage_btn, storage_override: RefCell::new(None), changing_sender: Cell::new(false),
            editor,
            quote: RefCell::new(quote),
            format,
            message,
            toggle, audience,
            pristine: RefCell::new(String::new()),
            recovery: Default::default(),
            state: Cell::new(SendState::Editing),
            completion,
        });
        c.init_sender();
        for (button, action) in [
            (send, Self::send as fn(&Rc<Self>)), (template, Self::save_template),
            (later, Self::send_later_dialog), (save, Self::postpone),
            (cancel, |c| c.window.close()), (attach, |c| c.pick_files(false)), (c.toggle.clone(), |c| c.toggle_reply_all()),
        ] {
            let w = c.weak();
            button.connect_clicked(move |_| {
                if let Some(c) = w.upgrade() { action(&c); }
            });
        }
        c.update_window_title();
        c.update_schedule_buttons();
        if let Some(at) = c.draft.borrow().send_at {
            c.say(&format!("Scheduled for {}", fmt_when(at)), false);
        }
        c.wire_headers();
        c.wire_attachments();
        c.wire_shortcuts();
        c.wire_close();
        c.wire_recovery();

        // Focus the body for replies and the recipient for new messages.
        if kind.is_some() {
            c.editor.view.grab_focus();
            c.place_reply_cursor();
        } else {
            c.to.grab_focus();
        }
        gui.send_queue.composers.borrow_mut().push(c.clone());
        c.window.present();
        c
    }

    fn place_reply_cursor(&self) {
        let buf = self.editor.view.buffer();
        let line = self.draft.borrow().reply_line;
        buf.place_cursor(&buf.iter_at_line(line as i32).unwrap_or_else(|| buf.start_iter()));
        self.editor.view.scroll_mark_onscreen(&buf.get_insert());
    }

    fn init_sender(self: &Rc<Self>) {
        let c = self;
        c.richen_signature();
        {
            let d = c.draft.borrow();
            let index = c.identities.iter().position(|(acct, a)| acct == &d.account && a.email.eq_ignore_ascii_case(&d.from.email)).unwrap_or(0);
            c.from.set_selected(index as u32);
        }
        c.load_security();
        let w = self.weak();
        glib::spawn_future_local(async move {
            let keys = gio::spawn_blocking(thurn_core::crypto::personal_key_addresses).await;
            if let (Some(c), Ok(keys)) = (w.upgrade(), keys) {
                *c.personal_keys.borrow_mut() = keys;
                c.update_security_visibility();
            }
        });
        c.update_toggle();
        c.place_shares();
        c.show_attachments();
        *c.pristine.borrow_mut() = c.snapshot();
    }

    fn change_format(&self, rich: bool) {
        let buf = self.editor.view.buffer();
        let cursor = buf.iter_at_mark(&buf.get_insert());
        let bound = buf.iter_at_mark(&buf.selection_bound());
        let below = cursor == bound && cursor.starts_line() && cursor.line() > 0 && cursor.line() as usize == self.draft.borrow().reply_line;
        let position = |at: gtk::TextIter| (at.line(), at.line_offset());
        let (insert, anchor, lines) = (position(cursor), position(bound), buf.line_count());
        let quoted_end = self.quote.borrow().as_ref().and_then(|q| q.intact(&self.editor)).map(|(_, b)| b);
        quote::switch(&self.editor, &mut self.quote.borrow_mut(), rich);
        self.richen_signature();
        self.place_shares();
        if below {
            self.place_reply_cursor();
        } else {
            let locate = |(line, offset): (i32, i32)| {
                let delta = if quoted_end.is_some_and(|end| line > end) { buf.line_count() - lines } else { 0 };
                let Some(mut it) = buf.iter_at_line(line + delta) else { return buf.end_iter() };
                let mut end = it;
                if !end.ends_line() { end.forward_to_line_end(); }
                it.set_line_offset(offset.min(end.line_offset()));
                it
            };
            buf.select_range(&locate(insert), &locate(anchor));
        }
    }

    fn wire_headers(self: &Rc<Self>) {
        let c = self;
        let w = self.weak();
        c.format.connect_selected_notify(move |d| {
            let Some(c) = w.upgrade() else { return };
            let rich = d.selected() == 1;
            if rich == c.editor.is_rich() { return; }
            let intact = c.quote.borrow().as_ref().and_then(|q| q.intact(&c.editor));
            if !rich && c.editor.loses_formatting(intact) {
                d.set_selected(1);
                let weak = c.weak();
                crate::dialogs::confirm(&c.window, "Switch to plain text?",
                    "This removes formatting and replaces inline pictures with text. File attachments stay attached.",
                    "Use Plain Text", move || {
                        if let Some(c) = weak.upgrade() {
                            c.change_format(false);
                            c.format.set_selected(0);
                        }
                    });
            } else {
                c.change_format(rich);
            }
        });
        let w = self.weak();
        c.from.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() {
                c.on_from_changed();
            }
        });
        let w = self.weak();
        c.from_other.connect_changed(move |_| {
            if let Some(c) = w.upgrade() { c.apply_sender_security(); }
        });
        let w = self.weak();
        c.security.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() { c.security_changed(); }
        });
        let w = self.weak();
        c.protocol.connect_selected_notify(move |_| {
            if let Some(c) = w.upgrade() {
                c.security_changed();
            }
        });
        for e in [&c.to, &c.cc, &c.bcc] {
            c.completion.attach(e);
            let w = self.weak();
            e.connect_changed(move |_| {
                if let Some(c) = w.upgrade() { c.update_audience(); }
            });
        }
    }

    fn wire_attachments(self: &Rc<Self>) {
        let w = self.weak();
        self.window.connect_is_active_notify(move |window| {
            if window.is_active() && let Some(c) = w.upgrade() && !c.busy() {
                c.show_attachments();
            }
        });
        let c = self;
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let w = self.weak();
        drop.connect_drop(move |_, value, _, _| {
            let (Some(c), Ok(files)) = (w.upgrade(), value.get::<gdk::FileList>()) else { return false };
            let paths: Vec<PathBuf> = files.files().iter().filter_map(|f| f.path()).collect();
            c.add_files(paths);
            true
        });
        c.window.add_controller(drop);

        let w = self.weak();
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
    }

    fn wire_shortcuts(self: &Rc<Self>) {
        let c = self;
        let keys = gtk::EventControllerKey::new();
        let w = self.weak();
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
    }

    fn wire_close(self: &Rc<Self>) {
        let c = self;
        let w = self.weak();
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
                .detail(format!("Save your changes to Drafts in {} or discard them.", c.draft_account()))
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
                        if let Some(g) = gui { g.resume_exit(); }
                    }
                    _ => c.edit_again(),
                }
            });
            glib::Propagation::Stop
        });
    }

    pub fn close(&self) {
        self.window.close();
    }

    fn forget(&self) {
        self.clear_recovery();
        if let Some(g) = self.gui.upgrade() {
            g.send_queue.composers.borrow_mut().retain(|x| !std::ptr::eq(x.as_ref(), self));
        }
    }

    fn snapshot(&self) -> String {
        let d = self.collect();
        format!("{:?}", (d.from, self.to.text(), self.cc.text(), self.bcc.text(), self.subject.text(), d.body, d.security, (d.html, d.attachments, d.shared, d.unresolved, d.send_at, self.reply_to.text(), d.priority, d.carried.iter().map(|a| &a.name).collect::<Vec<_>>())))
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

    fn on_from_changed(self: &Rc<Self>) {
        if self.changing_sender.get() { return; }
        let index = self.from.selected();
        if let Some((acct,_)) = self.identities.get(index as usize) {
            let d = self.draft.borrow();
            if d.account != *acct {
                if !d.shared.is_empty() {
                    let old = self.identities.iter().position(|(a,f)| *a == d.account && f.email.eq_ignore_ascii_case(&d.from.email)).unwrap_or(self.identities.len());
                    drop(d);
                    self.changing_sender.set(true);
                    self.from.set_selected(old as u32);
                    self.changing_sender.set(false);
                    return self.change_storage(acct, None, Some(index));
                }
                self.storage_override.take();
            }
        }
        self.apply_from();
        self.show_attachments();
    }

    fn apply_from(&self) {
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
            swap_signature(&self.editor.view.buffer(), &old, &new, d.reply_line != 0);
        }
        d.account = acct.clone();
        d.from = addr.clone();
        drop(d);
        self.update_window_title();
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

    pub(crate) fn update_window_title(&self) {
        let title = match (self.kind.get(), &self.original) {
            (Some(ReplyKind::All), _) => "Reply All",
            (Some(ReplyKind::List), _) => "Reply to List",
            (Some(ReplyKind::Sender), _) => "Reply",
            (None, Some(_)) => "Forward",
            (None, None) if self.draft.borrow().replaces.is_some() => "Edit Draft",
            (None, None) => "New Message",
        };
        self.window.set_title(Some(&format!("{title} — {} — thurn", self.draft_account())));
    }

    fn draft_account(&self) -> String {
        let d = self.draft.borrow();
        self.gui.upgrade().map_or_else(|| d.account.clone(), |g| g.account_label(&d.account))
    }

    fn recipients_edited(&self) -> bool {
        let d = self.draft.borrow();
        self.to.text() != list(&d.to) || self.cc.text() != list(&d.cc)
    }

    fn update_audience(&self) {
        let Some(kind) = self.kind.get() else { return };
        let edited = self.recipients_edited() || !self.bcc.text().is_empty();
        self.audience.set_visible(edited || kind == ReplyKind::All);
        let addresses: Vec<_> = [&self.to, &self.cc, &self.bcc].into_iter()
            .flat_map(|e| parse_addrs(&e.text())).map(|a| a.email).collect();
        let n = addresses.len();
        let scope = if edited { "Recipients changed" } else { "Reply All" };
        self.audience.set_text(&format!("{scope} · {n} recipient{}", if n == 1 { "" } else { "s" }));
        self.audience.set_tooltip_text(Some(&addresses.join("\n")));
    }

    fn update_toggle(&self) {
        self.update_audience();
        self.toggle.set_label(if self.kind.get() == Some(ReplyKind::All) { "⇄ Reply to Sender Only" } else { "⇄ Reply All" });
    }

    /// Reply ⇄ Reply all: only To and Cc change.
    fn toggle_reply_all(self: &Rc<Self>) {
        if self.recipients_edited() {
            let weak = self.weak();
            return crate::dialogs::confirm(&self.window, "Replace the edited recipients?",
                "Switching reply mode replaces To and Cc. Bcc stays unchanged.", "Replace Recipients", move || {
                    if let Some(c) = weak.upgrade() { c.switch_audience(); }
                });
        }
        self.switch_audience();
    }

    fn switch_audience(&self) {
        let (Some(kind), Some(original), Some(g)) = (self.kind.get(), &self.original, self.gui.upgrade()) else { return };
        let other = if kind == ReplyKind::All { ReplyKind::Sender } else { ReplyKind::All };
        match Draft::reply(&g.cfg(), &original.account, original.folder_role.as_deref(), &original.raw, other) {
            Ok(d) => {
                self.to.set_text(&list(&d.to));
                self.cc.set_text(&list(&d.cc));
                {
                    let mut draft = self.draft.borrow_mut();
                    draft.to = d.to;
                    draft.cc = d.cc;
                }
                self.kind.set(Some(other));
                self.update_toggle();
                self.update_window_title();
            }
            Err(e) => self.say(&format!("{e:#}"), true),
        }
    }

    pub(crate) fn say(&self, text: &str, error: bool) { crate::dialogs::show_status(&self.message, text, error); }


    fn pick_files(self: &Rc<Self>, share: bool) {
        let title = if share { "Share Files" } else { "Attach Files" };
        let dialog = gtk::FileDialog::builder().title(title).modal(true).build();
        let w = Rc::downgrade(self);
        dialog.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let (Some(c), Ok(files)) = (w.upgrade(), res) else { return };
            let paths: Vec<PathBuf> = (0..files.n_items())
                .filter_map(|i| files.item(i).and_downcast::<gio::File>())
                .filter_map(|f| f.path())
                .collect();
            if !share {
                c.add_files(paths);
            } else if let Some(s) = c.storage_menu() {
                c.prepare_links(paths, s, None);
            } else {
                c.say("Check File Sharing settings for this sender.", true);
            }
        });
    }

    fn prepare_links(self: &Rc<Self>, files: Vec<PathBuf>, settings: thurn_core::sharing::Settings, replace: Option<usize>) {
        let Some(g) = self.gui.upgrade() else {return};
        if self.state.get()!=SendState::Editing {return}
        self.state.set(SendState::Preparing);
        self.window.set_sensitive(false);
        self.say("Preparing a private copy for sharing…", false);
        let c = self.clone();
        let paths = g.paths.clone();
        glib::spawn_future_local(async move {
            let work = files.clone();
            let result = gio::spawn_blocking(move ||
                thurn_core::send::block_on(thurn_core::sharing::Pending::prepare(&paths, &settings, &work))
            ).await;
            c.edit_again();
            match result.unwrap_or_else(|_|Err(anyhow::anyhow!("File preparation stopped"))) {
                Ok((links, notices)) => {
                    if !notices.is_empty() {
                        c.state.set(SendState::Confirming);
                        let ask=gtk::AlertDialog::builder().message("Use the stored files?")
                            .detail(notices.join("\n")).buttons(["Cancel", "Use Stored Files"])
                            .cancel_button(0).default_button(0).build();
                        let result=ask.choose_future(Some(&c.window)).await;
                        c.edit_again();
                        if !matches!(result,Ok(1)) { return c.say("Sharing cancelled.",false); }
                    }
                    let mut d = c.draft.borrow_mut();
                    if let Some(i)=replace {d.attachments.remove(i);}
                    d.unresolved.retain(|u| !files.contains(u));
                    let mail=d.account.clone();
                    drop(d);
                    if let Err(e)=c.include_stored(&mail,links) {c.say(&e.to_string(),true)}
                }
                Err(e) => {
                    if replace.is_none() { c.draft.borrow_mut().unresolved.extend(files); }
                    c.say(&format!("Could not prepare shared files: {e:#}"), true);
                    c.show_attachments();
                }
            }
        });
    }

    fn show_attachments(self: &Rc<Self>) {
        self.recovery.changed.set(true);
        self.attach_box.remove_all();
        let d = self.draft.borrow();
        #[derive(Clone,Copy)]
        enum Source { Shared(usize), File(usize), Unresolved(usize), Carried(usize) }
        let files = d.attachments.iter().enumerate().map(|(i, p)| {
            let size = std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len());
            (p.file_name().unwrap_or_default().to_string_lossy(), size, Source::File(i))
        });
        // Paths listed by a saved draft are never read. Show them as missing until the user
        // attaches the file again.
        let unresolved = d.unresolved.iter().enumerate().map(|(i, p)| {
            (p.file_name().unwrap_or_default().to_string_lossy(), None, Source::Unresolved(i))
        });
        let carried = d.carried.iter().enumerate().map(|(i, c)| {
            (std::borrow::Cow::Borrowed(c.name.as_str()), Some(c.data.len() as u64), Source::Carried(i))
        });
        let settings = self.storage_menu();
        let shared = d.shared.iter().enumerate().map(|(i,p)| (std::borrow::Cow::Borrowed(p.name()),Some(p.size()),Source::Shared(i)));
        self.attach_box.set_visible(!d.shared.is_empty() || !d.attachments.is_empty() || !d.unresolved.is_empty() || !d.carried.is_empty());
        for (name, size, source) in files.chain(shared).chain(unresolved).chain(carried) {
            let tile = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            tile.add_css_class("attachment");
            let ctype = gio::content_type_guess(Some(name.as_ref()), None).0;
            tile.append(&gtk::Image::from_gicon(&gio::content_type_get_icon(&ctype)));
            let size = match size {
                Some(size) => {
                    let kb = size.div_ceil(1024);
                    if kb >= 1024 { format!("{:.1} MB", kb as f64 / 1024.0) } else { format!("{kb} KB") }
                }
                None => {
                    tile.add_css_class("error");
                    tile.set_tooltip_text(Some("Not attached: the file is missing or was listed by a saved draft. Attach it again or remove it before sending."));
                    "missing".into()
                }
            };
            tile.append(&gtk::Label::builder().label(format!("{name}\n{size}"))
                .tooltip_text(name.as_ref()).xalign(0.).max_width_chars(32)
                .ellipsize(gtk::pango::EllipsizeMode::Middle).build());
            if let Source::File(i)=source && let Some(s)=settings.clone() {
                let b=gtk::Button::with_label("Share as Link");
                let w=self.weak();
                let path=d.attachments[i].clone();
                b.connect_clicked(move |_| {
                    if let Some(c)=w.upgrade() {c.prepare_links(vec![path.clone()],s.clone(),Some(i));}
                });
                tile.append(&b);
            } else if let Source::Shared(i)=source {
                let f=&d.shared[i];
                let label=f.link_label();
                let label=match &settings {
                    Some(s) if s.id == f.storage() => format!("{label} · {}",s.name),
                    _ => format!("{label} · Check storage"),
                };
                let controls = gtk::Box::new(gtk::Orientation::Vertical, 2);
                tile.append(&controls);
                let caption = gtk::Label::builder().label(&label).xalign(0.)
                    .max_width_chars(42).ellipsize(gtk::pango::EllipsizeMode::End).build();
                if f.original().is_some() {
                    let toggle = gtk::CheckButton::new();
                    toggle.set_child(Some(&caption));
                    toggle.set_active(true);
                    toggle.set_tooltip_text(Some("Anyone with the link can download the file. Clear to attach the original file directly."));
                    let w = self.weak();
                    toggle.connect_toggled(move |_| {
                        let Some(c) = w.upgrade() else { return };
                        let mut d = c.draft.borrow_mut();
                        if let Some(path) = d.shared[i].original().map(std::path::Path::to_owned) {
                            c.remove_block(&d.shared.remove(i));
                            d.attachments.push(path);
                        }
                        drop(d);
                        c.show_attachments();
                    });
                    controls.append(&toggle);
                } else {
                    caption.set_tooltip_text(Some(&format!("{label}\nAnyone with the link can download the file.")));
                    controls.append(&caption);
                }
                if let Some(date)=f.expiry_date() {
                    let renew=gtk::CheckButton::with_label("Renew on Send");
                    renew.set_active(f.renew());
                    renew.set_tooltip_text(Some(&format!("Current link expires {date}. Renewing disables it in every previous email.")));
                    let w=self.weak();
                    renew.connect_toggled(move |b|{
                        let Some(c)=w.upgrade() else{return};
                        c.draft.borrow_mut().shared[i].set_renew(b.is_active());
                        c.say(if b.is_active(){"Sending will invalidate the old link in every previous email."}
                            else{"The existing link will keep its expiration."},false);
                        c.show_attachments();
                    });
                    controls.append(&renew);
                }
            }
            let remove = gtk::Button::from_icon_name("window-close-symbolic");
            remove.add_css_class("flat");
            remove.set_tooltip_text(Some("Remove"));
            let w = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                let Some(c) = w.upgrade() else { return };
                {
                    let mut d = c.draft.borrow_mut();
                    match source {
                        Source::File(i) => { d.attachments.remove(i); }
                        Source::Shared(i) => c.remove_block(&d.shared.remove(i)),
                        Source::Unresolved(i) => { d.unresolved.remove(i); }
                        Source::Carried(i) => { d.carried.remove(i); }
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
            g.pending_exit.take();
        }
    }

    fn send(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let mut d = self.collect();
        d.send_at = None;
        if let Err(e) = d.check() {
            return self.say(&format!("Cannot send: {e:#}"), true);
        }
        self.review_delivery(d, Self::check_attachment);
    }

    fn review_delivery(self: &Rc<Self>, d: Draft, proceed: fn(&Rc<Self>, Draft)) {
        let Some(g) = self.gui.upgrade() else { return };
        match thurn_core::send::unconfirmed_id(&g.paths, &d) {
            Ok(Some(id)) => self.review_retry(d, &id, proceed),
            Ok(None) => proceed(self, d),
            Err(e) => self.say(&format!("Cannot check the previous delivery attempt. {e}"), true),
        }
    }

    fn review_retry(self: &Rc<Self>, d: Draft, id: &str, proceed: fn(&Rc<Self>, Draft)) {
        let Some(g) = self.gui.upgrade() else { return };
        let sent = g.store.messages_with_id(&d.account, id);
        let found = sent.as_ref().ok().and_then(|rows| rows.iter()
            .find(|(_, role)| role.as_deref() == Some("sent")).map(|(id, _)| *id));
        let detail = if found.is_some() {
            "A message with the same Message-ID is already in Sent. Sending again could deliver a duplicate."
        } else if sent.is_err() {
            "Thurn couldn’t check Sent. Check the outgoing server before retrying to avoid a duplicate."
        } else {
            "No matching Message-ID is in the local Sent folder yet. The server may still have accepted the first copy. Check before retrying."
        };
        self.state.set(SendState::Confirming);
        let mut choices = vec!["Keep Editing", "Send Another Copy"];
        if d.send_at.is_some() { choices[1] = "Schedule Another Copy"; }
        if found.is_some() { choices.push("View Sent Copy"); }
        let ask = gtk::AlertDialog::builder().message("The previous send was unconfirmed").detail(detail)
            .buttons(choices).cancel_button(0).default_button(0).modal(true).build();
        let weak = self.weak();
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(c) = weak.upgrade() else { return };
            c.state.set(SendState::Editing);
            if r == Ok(1) { return proceed(&c, d); }
            c.edit_again();
            if r == Ok(2) && let Some(id) = found && let Ok(Some(row)) = g.store.row(id) {
                crate::msgwin::MessageWindow::open_related(&g, row);
            }
        });
    }

    fn check_attachment(self: &Rc<Self>, d: Draft) {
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
            Ok(1) => { c.edit_again(); c.pick_files(false); }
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
            let result = crate::jobs::work("unlock", move || {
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
        self.checkpoint(true);
        self.state.set(SendState::Queued);
        self.window.set_visible(false);
        if !g.queue_send(d, self.clone()) { log::error!("Composer already has a pending send"); }
    }

    /// Tests: put a picture in the text and build the message.
    #[cfg(feature = "dev-shots")]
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
        let dlg = gtk::Window::builder().title("Send Later").transient_for(&self.window).modal(true).destroy_with_parent(true).build();
        crate::dialogs::dismiss_on_escape(&dlg);
        let b = crate::dialogs::dialog_panel();
        let note = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(48)
            .label("Thurn or its sync process must be running to send on time. Otherwise delivery starts at the next sync.").build();
        b.append(&note);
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
            let (w, d) = (Rc::downgrade(self), dlg.downgrade());
            btn.connect_clicked(move |_| {
                if let (Some(c), Some(d)) = (w.upgrade(), d.upgrade()) {
                    d.close();
                    c.schedule(t);
                }
            });
            b.append(&btn);
        }
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let cal = gtk::Calendar::new();
        cal.update_property(&[gtk::accessible::Property::Label("Delivery date")]);
        b.append(&cal);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&gtk::Label::new(Some("at")));
        let hour = gtk::SpinButton::with_range(0.0, 23.0, 1.0);
        let minute = gtk::SpinButton::with_range(0.0, 55.0, 5.0);
        hour.update_property(&[gtk::accessible::Property::Label("Delivery hour")]);
        minute.update_property(&[gtk::accessible::Property::Label("Delivery minute")]);
        // Advance the instant first so midnight and DST jumps carry the date too.
        let initial = next_send_time(now.timestamp()).to_zoned(now.time_zone().clone());
        if let Ok(date) = glib::DateTime::from_unix_local(initial.timestamp().as_second()) {
            cal.select_day(&date);
        }
        hour.set_value(f64::from(initial.hour()));
        minute.set_value(f64::from(initial.minute()));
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
        b.append(&row);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let cancel = gtk::Button::with_label("Cancel");
        let window = dlg.downgrade();
        cancel.connect_clicked(move |_| { if let Some(w) = window.upgrade() { w.close(); } });
        let go = gtk::Button::builder().css_classes(["suggested-action"]).hexpand(true).build();
        actions.append(&cancel);
        actions.append(&go);
        let selected = {
            let (day, h, m) = (cal.downgrade(), hour.downgrade(), minute.downgrade());
            Rc::new(move || {
                let date = crate::calendar::selected_date(&day.upgrade()?.date())?;
                Tz::LOCAL.strict(date.at(h.upgrade()?.value_as_int() as i8, m.upgrade()?.value_as_int() as i8, 0, 0))
            })
        };
        let refresh = {
            let (button, selected) = (go.downgrade(), selected.clone());
            Rc::new(move || {
                let Some(button) = button.upgrade() else { return };
                let time = selected();
                let now = Timestamp::now();
                button.set_sensitive(time.is_some_and(|t| t > now));
                button.set_label(&match time {
                    Some(t) if t > now => format!("Send {}", fmt_when(t.as_second())),
                    Some(_) => "Choose a future time".into(),
                    None => "Choose a valid local time".into(),
                });
            })
        };
        refresh();
        for spinner in [hour, minute] {
            let update = refresh.clone();
            spinner.connect_value_changed(move |_| update());
        }
        let update = refresh.clone();
        cal.connect_day_selected(move |_| update());
        let (w, d) = (self.weak(), dlg.downgrade());
        go.connect_clicked(move |_| {
            let (Some(c), Some(d)) = (w.upgrade(), d.upgrade()) else { return };
            if let Some(t) = selected().filter(|t| *t > Timestamp::now()) {
                d.close();
                c.schedule(t.as_second());
            } else { refresh(); }
        });
        if let Some(cur) = self.draft.borrow().send_at {
            let un = gtk::Button::with_label(&format!("Don't Send Later (now {})", fmt_when(cur)));
            let (w, d) = (Rc::downgrade(self), dlg.downgrade());
            un.connect_clicked(move |_| {
                if let (Some(c), Some(d)) = (w.upgrade(), d.upgrade()) {
                    c.draft.borrow_mut().send_at = None;
                    c.update_schedule_buttons();
                    c.say("Not scheduled. Send it now, or Save Draft to keep it.", false);
                    d.close();
                }
            });
            b.append(&un);
        }
        // Cancel and Send stay below the scrolled part, always visible.
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.append(&gtk::ScrolledWindow::builder().child(&b).propagate_natural_width(true)
            .propagate_natural_height(true).max_content_height(620).vexpand(true).build());
        actions.set_margin_start(16);
        actions.set_margin_end(16);
        actions.set_margin_bottom(16);
        outer.append(&actions);
        dlg.set_child(Some(&outer));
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
        self.review_delivery(d, |c, d| c.submit(d, thurn_core::send::ComposeAction::Schedule));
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

    pub fn busy(&self) -> bool { matches!(self.state.get(), SendState::Preparing | SendState::Unlocking | SendState::Submitting) }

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
        let destination = self.draft_account();
        self.say(if !sending { "Saving to Drafts…" } else if !draft.shared.is_empty() { "Uploading shared files…" } else { "Sending…" }, false);
        #[cfg(test)]
        let result = if let Some(rx) = SUBMIT.take() {
            SUBMITTED.with_borrow_mut(|sent| sent.extend(draft.recipients()));
            rx
        } else { g.engine.compose(draft, action) };
        #[cfg(not(test))]
        let result = g.engine.compose(draft, action);
        // A failed send must be able to restore the original editor.
        let editor = self.clone();
        glib::spawn_future_local(async move {
            let outcome = crate::jobs::reply(result).await.unwrap_or_else(|_| Err("The mail engine stopped before confirming the operation.".into()));
            match outcome {
                Ok(message) => {
                    editor.state.set(SendState::Editing);
                    let message = if sending { message } else {
                        format!("{destination} · {message} Saved locally. Server sync pending.")
                    };
                    g.set_status(&message, false);
                    editor.done();
                    g.resume_exit();
                }
                Err(error) => {
                    editor.edit_again();
                    editor.say(&error, true);
                    g.set_status(&error, true);
                }
            }
        });
    }
}

/// A button by its label anywhere inside a widget (tests and demos).
#[cfg(any(test, feature = "dev-shots"))]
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

fn next_send_time(now: jiff::Timestamp) -> jiff::Timestamp {
    let at = now.as_second() + 3600;
    jiff::Timestamp::from_second(at + (-at).rem_euclid(300)).unwrap()
}

#[test]
fn custom_send_time_carries_the_date() {
    let now = "2026-12-31T23:58:00Z".parse().unwrap();
    assert_eq!(next_send_time(now), "2027-01-01T01:00:00Z".parse::<jiff::Timestamp>().unwrap());
}


pub fn fmt_when(t: i64) -> String {
    thurn_core::format_local(t, "%a %-d %b %Y %H:%M %Z")
}

/// Replace the old identity's signature or add it after the reply area.
fn swap_signature(buf: &gtk::TextBuffer, old: &str, new: &str, below: bool) {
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
    if below {
        buf.insert(&mut buf.end_iter(), &format!("\n\n{new}\n"));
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

#[cfg(feature = "dev-shots")]
mod demo;
#[cfg(feature = "dev-shots")]
pub use demo::{demo, demo_quote, demo_rich, snapshot};

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn unlock_queues_one_validated_draft() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    use std::sync::mpsc::channel;
    let (_app, g, db, _, _) = test_mailboxes()?;
    g.open_mailto("mailto:test@example.org?subject=Original");
    let c = g.send_queue.composers.borrow().last().unwrap().clone();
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
    assert_eq!(g.send_queue.pending.borrow()[0].draft.to[0].email, "test@example.org");
    assert!(!g.queue_send(c.collect(), c.clone()));
    assert_eq!(g.send_queue.pending.borrow().len(), 1);
    g.undo_send();
    assert!(c.window.is_visible() && c.window.is_sensitive());

    for cancel in [true, false] {
        let (tx, rx) = channel();
        UNLOCK.set(Some(rx));
        c.send();
        g.request_quit();
        assert!(g.pending_exit.borrow().is_some());
        if cancel { tx.send(Err("Canceled".into()))?; }
        drop(tx);
        wait(|| c.state.get() == SendState::Editing);
        assert!(c.message.text().contains(if cancel { "Canceled" } else { "stopped" }));
        assert!(g.pending_exit.borrow().is_none() && g.send_queue.pending.borrow().is_empty());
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
    g.flush_sends(std::time::Instant::now() + g.cfg().compose.undo_delay());
    assert_eq!(c.state.get(), SendState::Editing);
    assert!(c.window.is_visible() && c.window.is_sensitive());

    c.editor.view.buffer().set_text("Hello");
    g.connectivity.network.set_online(true);
    for save in [false, true] {
        let (tx, rx) = channel();
        SUBMIT.set(Some(rx));
        if save { c.postpone() } else { c.send(); g.flush_sends(std::time::Instant::now() + g.cfg().compose.undo_delay()); }
        assert_eq!(c.state.get(), SendState::Submitting);
        c.send();
        if save { tx.send(Err("Failed".into()))?; }
        drop(tx);
        wait(|| c.state.get() == SendState::Editing);
        assert!(g.send_queue.pending.borrow().is_empty() && c.window.is_sensitive());
    }

    for seconds in [60, 0] {
        std::sync::Arc::make_mut(&mut g.cfg.borrow_mut()).compose.undo_send_seconds = Some(seconds);
        let (tx, rx) = channel();
        SUBMIT.set(Some(rx));
        c.send();
        if seconds == 60 {
            g.flush_sends(std::time::Instant::now() + std::time::Duration::from_secs(30));
            assert_eq!(c.state.get(), SendState::Queued);
            let button = crate::local_pim_test::find(g.undo.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Send Now")).unwrap();
            button.emit_clicked();
        }
        assert!(g.send_queue.pending.borrow().is_empty());
        assert_eq!(c.state.get(), SendState::Submitting);
        tx.send(Err("Test failure".into()))?;
        wait(|| c.state.get() == SendState::Editing);
    }
    std::sync::Arc::make_mut(&mut g.cfg.borrow_mut()).compose.undo_send_seconds = None;
    let sent = db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"Subject: Copy\r\nMessage-ID: <attempt@example.org>\r\n\r\nHello";
    db.insert_headers(sent, &[thurn_core::store::parse_header(1, raw, Some(1), 50, 0)])?;
    db.store_body(sent, 1, raw)?;
    let mut retry = c.collect();
    retry.account = "first".into();
    c.review_retry(retry.clone(), "attempt@example.org", |_, _| panic!("unexpected retry"));
    click_dialog("View Sent Copy");
    wait(|| c.state.get() == SendState::Editing);
    c.review_retry(retry, "missing@example.org", |_, _| panic!("unexpected retry"));
    click_dialog("Keep Editing");
    wait(|| c.state.get() == SendState::Editing);
    assert!(g.send_queue.pending.borrow().is_empty());
    Ok(())
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn compose_controls_preserve_edits() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let raw = b"From: sender@example.org\r\nTo: first@example.org, peer@example.org\r\nSubject: Hello\r\n\r\nbody";
    let draft = Draft::reply(&g.cfg(), "first", None, raw, ReplyKind::All)?;
    let original = OriginalMessage { account: "first".into(), folder_role: None, raw: raw.to_vec() };
    let c = Compose::open(&g, draft, Some(quote::Response { original, quote: None }), Some(ReplyKind::All));
    assert_eq!(c.window.title().as_deref(), Some("Reply All — first — thurn"));
    assert!(c.audience.get_visible() && c.audience.text().contains("2 recipients"));
    // The longer Reply All toggle should go into More without pushing the
    // format selector out of reach or overlaying the Send row with a scrollbar.
    c.window.set_visible(false);
    c.window.set_default_size(700, 700);
    c.window.present();
    let toolbar = c.format.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>().unwrap();
    let a = toolbar.hadjustment();
    wait(|| c.format.is_mapped() && !c.toggle.is_mapped() && a.page_size() > 0. && a.upper() <= a.page_size());
    assert!(!toolbar.hscrollbar().is_mapped());
    let more = crate::local_pim_test::find(toolbar.upcast_ref(), &|b: &gtk::MenuButton| b.label().as_deref() == Some("More")).unwrap();
    assert!(more.is_mapped());
    let popup = more.popover().unwrap();
    assert!(crate::local_pim_test::find(popup.upcast_ref(), &|b: &gtk::Button| b.label() == c.toggle.label()).is_some());
    c.to.set_text("edit@example.org");
    assert!(c.audience.text().contains("changed"));
    c.toggle_reply_all();
    click_dialog("Cancel");
    assert_eq!(c.to.text(), "edit@example.org");
    c.bcc.set_text("private@example.org");
    c.toggle_reply_all();
    click_dialog("Replace Recipients");
    wait(|| c.kind.get() == Some(ReplyKind::Sender));
    assert_eq!(c.window.title().as_deref(), Some("Reply — first — thurn"));
    assert_eq!(c.bcc.text(), "private@example.org");
    assert!(c.to.text().contains("sender@example.org") && c.cc.text().is_empty());
    let buf = c.editor.view.buffer();
    buf.set_text("");
    buf.insert_at_cursor("Hello");
    buf.select_range(&buf.start_iter(), &buf.end_iter());
    c.format.set_selected(1);
    assert!(buf.selection_bounds().is_some() && buf.can_undo());
    c.editor.style("b", true);
    c.format.set_selected(0);
    click_dialog("Cancel");
    assert!(c.editor.is_rich() && buf.selection_bounds().is_some());
    Ok(())
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn share_large_attachments_and_undo_without_storage_access() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let root = &g.paths.data_dir;
    std::fs::write(root.join("file-sharing.json"), r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#)?;
    let small = root.join("small.txt");
    let big = root.join("large.pdf");
    std::fs::write(&small, "Text")?;
    std::fs::File::create(&big)?.set_len(1_000_000)?;
    g.open_mailto("mailto:test@example.org?subject=Links");
    let c = g.send_queue.composers.borrow().last().unwrap().clone();
    // The stored-file picker is available even when the sender cannot switch accounts.
    assert!(c.storage_btn.is_visible());
    let menu = c.storage_btn.popover().unwrap();
    find_button(menu.upcast_ref(), "Share Stored File…").unwrap().emit_clicked();
    let picker = gtk::Window::list_toplevels().into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Share Stored File — bucket")).unwrap();
    assert!(find_button(picker.upcast_ref(), "Include Selected Files").is_some());
    assert!(find_button(picker.upcast_ref(), "Upload Files…").is_none());
    picker.close();
    c.add_files(vec![small.clone(), big.clone()]);
    assert!(c.busy());
    wait(|| !c.busy());
    assert_eq!(c.collect().attachments, [small]);
    assert_eq!(c.collect().shared[0].name(), "large.pdf");
    find_button(c.attach_box.upcast_ref(), "Share as Link").unwrap().emit_clicked();
    wait(|| !c.busy());
    assert_eq!(c.collect().shared.len(), 2);
    std::fs::remove_file(big)?;
    c.send();
    wait(|| c.state.get() == SendState::Queued);
    g.undo_send();
    assert!(c.collect().attachments.is_empty());
    assert_eq!(c.collect().shared.len(), 2);
    assert!(c.window.is_sensitive());
    let accounts = thurn_core::sharing::Accounts::load(&g.paths)?;
    let grid = crate::sharing::Form::new(&accounts.storage[0]).grid;
    let storage = grid.child_at(1, 1).and_downcast::<gtk::DropDown>().unwrap();
    assert_eq!(storage.selected(), 2);
    let bucket = grid.child_at(1, 4).and_downcast::<gtk::Entry>().unwrap();
    let key = grid.child_at(1, 6).and_downcast::<gtk::PasswordEntry>().unwrap();
    bucket.set_text("corrected-bucket");
    assert_eq!(key.placeholder_text().as_deref(), Some("Leave blank to keep the saved key"));
    storage.set_selected(1);
    assert_eq!(key.placeholder_text().as_deref(), Some("Re-enter the secret key"));
    assert!(key.text().is_empty());
    let endpoint = grid.child_at(1, 3).and_downcast::<gtk::Entry>().unwrap();
    assert_eq!(endpoint.text(), "https://s3.us-west-004.backblazeb2.com");
    storage.set_selected(3);
    assert!(endpoint.is_editable());
    Ok(())
}

#[test]
#[ignore = "requires GTK and a temporary THURN_HOME"]
fn undo_staggered_sends() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, g, _, _, _) = test_mailboxes()?;
    let queue = |who: &str| {
        g.open_mailto(&format!("mailto:{who}@example.org?subject=Same"));
        let c = g.send_queue.composers.borrow().last().unwrap().clone();
        c.send();
        assert_eq!(c.state.get(), SendState::Queued);
        c
    };
    for first in [true, false] {
        g.window.set_visible(false);
        let a = queue("alice");
        assert!(g.window.is_visible());
        g.send_queue.pending.borrow_mut()[0].due -= std::time::Duration::from_secs(4);
        let b = queue("bob");
        g.request_quit();
        assert!(g.pending_exit.borrow().is_some());
        assert_eq!(g.send_queue.pending.borrow().len(), 2);
        g.set_status("Background sync failed", true);
        let row = if first { g.undo.first_child() } else { g.undo.last_child() }.unwrap();
        let undo = row.last_child().and_downcast::<gtk::Button>().unwrap();
        undo.emit_clicked();
        undo.emit_clicked(); // stale click must not touch the other send
        let (held, sending, who) = if first { (a, b, "bob") } else { (b, a, "alice") };
        assert!(held.window.is_visible() && held.window.is_sensitive());
        assert!(g.pending_exit.borrow().is_none());
        assert_eq!(sending.state.get(), SendState::Queued);
        let (tx, rx) = std::sync::mpsc::channel();
        g.connectivity.network.set_online(true);
        SUBMIT.set(Some(rx));
        g.send_queue.pending.borrow_mut()[0].due = std::time::Instant::now();
        g.flush_sends(std::time::Instant::now());
        assert_eq!(SUBMITTED.take(), [format!("{who}@example.org")]);
        assert!(!g.undo.get_visible());
        tx.send(Ok("Sent".into()))?;
        wait(|| sending.state.get() == SendState::Editing);
        held.done();
    }
    Ok(())
}


#[test]
#[ignore = "requires isolated GTK and an empty THURN_HOME"]
fn trim_follows_editor_release_not_close_attempt() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, ..) = test_mailboxes()?;
    g.open_mailto("mailto:test@example.org");
    let c = g.send_queue.composers.borrow().last().unwrap().clone();
    wait(|| !c.pristine.borrow().is_empty());
    c.subject.set_text("Keep this draft");
    c.close();
    click_dialog("Keep Writing");
    wait(|| c.state.get() == SendState::Editing);
    assert_eq!(g.engine.closed_composers.get(), 0);
    c.close();
    click_dialog("Discard");
    wait(|| g.send_queue.composers.borrow().is_empty());
    assert_eq!(g.engine.closed_composers.get(), 0, "a remaining owner still retains editor memory");
    let editor = Rc::downgrade(&c);
    drop(c);
    wait(|| g.engine.closed_composers.get() == 1);
    assert!(editor.upgrade().is_none());
    Ok(())
}
