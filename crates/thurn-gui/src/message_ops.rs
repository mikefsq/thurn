use super::*;
use crate::dialogs::{ask_text, confirm};
#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use std::cell::RefCell;

const EML_TITLE: &str = "Save Original EML with All Headers and Attachments";

#[derive(Clone, Copy)]
pub(crate) enum Output { Print, Pdf, Eml }

/// Never overwrite another export or an existing file, even if subjects collide.
pub(super) fn export_eml(dir: &std::path::Path, base: &str, raw: &[u8],
                         suffixes: &mut std::collections::HashMap<String, usize>) -> std::io::Result<std::path::PathBuf> {
    let n = suffixes.entry(base.to_owned()).or_default();
    loop {
        *n += 1;
        let path = dir.join(if *n == 1 { format!("{base}.eml") } else { format!("{base} ({n}).eml") });
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(e) = std::io::Write::write_all(&mut file, raw) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

fn save_message(status: gtk::Label, path: std::path::PathBuf,
                read: impl FnOnce() -> anyhow::Result<std::sync::Arc<Vec<u8>>> + Send + 'static) {
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            let timer = crate::profile::Timer::start();
            let data = read()?;
            std::fs::write(&path, &**data)?;
            timer.record("gtk_save_message", data.len());
            anyhow::Ok(path)
        }).await;
        status.set_text(&match result {
            Ok(Ok(path)) => format!("Saved {}", path.display()),
            Ok(Err(e)) => format!("Not saved: {e:#}"),
            Err(_) => "Save interrupted".into(),
        });
    });
}

#[derive(Clone, Copy)]
enum Load { Selection, Window, Complete }

struct Preparing(gtk::Window);

impl Drop for Preparing {
    fn drop(&mut self) { self.0.close(); }
}

impl Gui {
    fn with_selected_raw(&self, then: impl FnOnce(&Rc<Gui>, store::Row, String, Vec<u8>) + 'static) {
        let Some(row) = self.list.selected() else { return self.set_status("select one message first", false) };
        self.with_row_raw(row, Load::Selection, then);
    }

    fn with_row_raw(&self, row: store::Row, target: Load,
                    then: impl FnOnce(&Rc<Gui>, store::Row, String, Vec<u8>) + 'static) {
        let Some(account) = self.account_of(row.folder_id) else { return };
        let (weak, paths, id) = (self.weak.clone(), self.paths.clone(), row.id);
        glib::spawn_future_local(async move {
            let raw = gio::spawn_blocking(move || {
                let timer = crate::profile::Timer::start();
                let store = store::Store::open_reader(&paths)?;
                let raw = match target {
                    Load::Complete => Some(store.load_complete_body(id)?.ok_or_else(|| anyhow::anyhow!("The message or its attachments could not be downloaded."))?),
                    _ => store.load_body(id)?,
                };
                timer.record("gtk_load_message", raw.as_ref().map_or(0, Vec::len));
                anyhow::Ok(raw)
            }).await;
            let Some(g) = weak.upgrade().filter(|g| !matches!(target, Load::Selection) || g.list.selected().is_some_and(|r| r.id == id)) else { return };
            match raw {
                Ok(Ok(Some(raw))) => then(&g, row, account, raw),
                Ok(Ok(None)) => {
                    g.engine.send(&account, Cmd::FetchBody(id));
                    g.set_status("the message is still downloading — try again in a moment", false);
                }
                Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
                Err(_) => g.set_status("Message loading interrupted", true),
            }
        });
    }

    /// View → Message Source (Ctrl+U), or only the headers.
    pub(crate) fn show_source(&self, headers_only: bool) {
        self.with_selected_raw(move |g, row, _, raw| g.source_window(g.window.upcast_ref(), row, Arc::new(raw), headers_only));
    }

    pub(crate) fn window_source(&self, parent: &gtk::Window, row: store::Row, headers_only: bool) {
        if let Some(raw) = self.files.borrow().get(&row.id).cloned() {
            return self.source_window(parent, row, raw, headers_only);
        }
        let parent = parent.downgrade();
        self.with_row_raw(row, Load::Window, move |g, row, _, raw| {
            if let Some(parent) = parent.upgrade().filter(|w| w.get_visible()) {
                g.source_window(&parent, row, Arc::new(raw), headers_only);
            }
        });
    }

    fn source_window(&self, parent: &gtk::Window, row: store::Row, raw: Arc<Vec<u8>>, headers_only: bool) {
        let timer = crate::profile::Timer::start();
        const MAX: usize = 2 * 1024 * 1024;
        let text = String::from_utf8_lossy(&raw[..raw.len().min(MAX)]).replace("\r\n", "\n").replace('\0', "�");
        let shown = if headers_only { text.split("\n\n").next().unwrap_or("") } else { &text };
        let win = gtk::Window::builder()
            .title(format!("{} — {}", if headers_only { "Headers" } else { "Source" }, row.subject))
            .transient_for(parent)
            .default_width(900)
            .default_height(700)
            .build();
        let view = gtk::TextView::builder().monospace(true).editable(false).wrap_mode(gtk::WrapMode::Char).left_margin(6).top_margin(4).build();
        view.buffer().set_text(shown);
        timer.record("gtk_source_preview", shown.len());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_margin_start(6);
        bar.set_margin_end(6);
        bar.set_margin_top(6);
        bar.set_margin_bottom(6);
        let find = gtk::SearchEntry::builder().placeholder_text("Find").hexpand(true).build();
        let copy = gtk::Button::with_label("Copy Displayed Text");
        let buffer = view.buffer();
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&buffer.text(&buffer.start_iter(), &buffer.end_iter(), true));
        });
        let partial = row.id >= 0 && self.store.is_partial(row.id).unwrap_or(true);
        let save = gtk::Button::with_label(if partial { "Download and Save Full EML…" } else { "Save Full EML…" });
        bar.append(&find);
        bar.append(&copy);
        bar.append(&save);
        if raw.len() > MAX && shown.len() == text.len() {
            bar.append(&gtk::Label::new(Some("Showing the first 2 MiB.")));
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        b.append(&bar);
        b.append(&gtk::Label::builder().xalign(0.0).wrap(true).margin_start(8).margin_bottom(6).css_classes(["dim"])
            .label("Check for private addresses, routing details and tokens before sharing. Saving includes the full message and attachments.").build());
        b.append(&gtk::ScrolledWindow::builder().child(&view).vexpand(true).build());
        win.set_child(Some(&b));
        let v = view.clone();
        let search = move |e: &gtk::SearchEntry, from_cursor: bool| {
            let buf = v.buffer();
            let start = if from_cursor { buf.iter_at_mark(&buf.selection_bound()) } else { buf.start_iter() };
            let flags = gtk::TextSearchFlags::CASE_INSENSITIVE;
            let hit = start.forward_search(&e.text(), flags, None).or_else(|| buf.start_iter().forward_search(&e.text(), flags, None));
            if let Some((a, z)) = hit {
                buf.select_range(&a, &z);
                v.scroll_to_iter(&mut a.clone(), 0.1, false, 0.0, 0.0);
            }
        };
        let s1 = Rc::new(search);
        let s2 = s1.clone();
        find.connect_search_changed(move |e| s1(e, false));
        find.connect_activate(move |e| s2(e, true));
        let (w, subject) = (win.downgrade(), row.subject);
        let self_status = self.status.clone();
        let weak = self.weak.clone();
        save.connect_clicked(move |_| {
            if partial {
                if let (Some(g), Some(parent)) = (weak.upgrade(), w.upgrade()) {
                    g.output_messages(&parent, vec![row.id], subject.clone(), Output::Eml);
                }
                return;
            }
            let name: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
            let d = gtk::FileDialog::builder().title(EML_TITLE).initial_name(format!("{}.eml", name.trim())).build();
            let Some(w) = w.upgrade() else { return };
            let raw = raw.clone();
            let status = self_status.clone();
            d.save(Some(&w), None::<&gio::Cancellable>, move |f| {
                if let Ok(f) = f
                    && let Some(p) = f.path()
                {
                    save_message(status, p, move || Ok(raw));
                }
            });
        });
        let keys = gtk::EventControllerKey::new();
        let (w, f) = (win.downgrade(), find.clone());
        keys.connect_key_pressed(move |_, k, _, m| {
            if k == gdk::Key::Escape {
                if let Some(w) = w.upgrade() { w.close(); }
                return glib::Propagation::Stop;
            }
            if m.intersects(crate::SHORTCUT) && k == gdk::Key::f {
                f.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        win.add_controller(keys);
        win.present();
    }

    /// Go → next/previous message, or next/previous unread one.
    pub(crate) fn go(&self, forward: bool, unread: bool) {
        if let Some(next) = self.list.paged_neighbor(self.list.selected().map(|r| r.id), forward, unread, false) {
            return match next {
                Some(id) => self.list.go_to(id),
                None => self.set_status(if unread { "No further unread messages" } else { "no more messages" }, false),
            };
        }
        let rows = self.list.ordered();
        let here = self.list.selected().and_then(|r| rows.iter().position(|x| x.id == r.id));
        let want = |r: &store::Row| !unread || r.flags & store::SEEN == 0;
        let found = match (here, forward) {
            (Some(i), true) => rows[i + 1..].iter().find(|r| want(r)),
            (Some(i), false) => rows[..i].iter().rev().find(|r| want(r)),
            (None, true) => rows.iter().find(|r| want(r)),
            (None, false) => rows.iter().rev().find(|r| want(r)),
        };
        match found {
            Some(r) => self.list.go_to(r.id),
            None if self.rows.opening_visible.get() => self.set_status("Loading more messages…", false),
            None => self.set_status(if unread { "No further unread messages" } else { "no more messages" }, false),
        }
    }

    pub(crate) fn find_open(&self) {
        if !self.preview.empty.is_visible() {
            self.preview.find_bar.set_visible(true);
            self.preview.find_entry.grab_focus();
            self.preview.find_entry.select_region(0, -1);
        }
    }

    /// A fresh search starts at the top. Repeated searches advance from the active match.
    pub(crate) fn find_run(self: &Rc<Self>, again: bool, forward: bool) {
        let text = self.preview.find_entry.text().to_string();
        #[cfg(feature = "blitz")]
        if self.preview.stack.visible_child_name().as_deref() == Some("html") {
            if again {
                self.html.find_again(forward);
            } else {
                let note = self.preview.find_note.clone();
                let empty = text.is_empty();
                self.html.find(&text, move |n| {
                    note.set_text(&if empty { String::new() } else if n == 0 { "not found".into() } else { format!("{n} found") });
                });
            }
            return;
        }
        let view = &self.preview.text;
        let buf = view.buffer();
        if text.is_empty() {
            self.preview.find_note.set_text("");
            return;
        }
        let flags = gtk::TextSearchFlags::CASE_INSENSITIVE | gtk::TextSearchFlags::TEXT_ONLY;
        let mut n = 0;
        let mut it = buf.start_iter();
        while let Some((_, z)) = it.forward_search(&text, flags, None) {
            n += 1;
            it = z;
        }
        self.preview.find_note.set_text(&if n == 0 { "not found".into() } else { format!("{n} found") });
        let (sel_a, sel_z) = buf.selection_bounds().unwrap_or((buf.start_iter(), buf.start_iter()));
        let hit = match (again, forward) {
            (false, _) => buf.start_iter().forward_search(&text, flags, None),
            (true, true) => sel_z.forward_search(&text, flags, None).or_else(|| buf.start_iter().forward_search(&text, flags, None)),
            (true, false) => sel_a.backward_search(&text, flags, None).or_else(|| buf.end_iter().backward_search(&text, flags, None)),
        };
        if let Some((a, z)) = hit {
            buf.select_range(&a, &z);
            view.scroll_to_iter(&mut a.clone(), 0.2, false, 0.0, 0.0);
        }
    }

    /// Reopen drafts in place. Use a new composition for Edit as New elsewhere.
    pub(crate) fn compose_from_message(self: &Rc<Self>, mode: &str) {
        if let Some(row) = self.list.selected() {
            self.prepare_composition(mode, row);
        } else {
            self.set_status("Select a message first", false);
        }
    }

    /// Keep the chosen row through the download even if the selection moves.
    /// Closing the progress window cancels opening the editor, not the cache fill.
    pub(super) fn prepare_composition(self: &Rc<Self>, mode: &str, row: store::Row) {
        let mode = mode.to_owned();
        let progress = if !row.has_body || self.store.is_partial(row.id).unwrap_or(false) {
            let window = gtk::Window::builder().title("Preparing Message").transient_for(&self.window)
                .destroy_with_parent(true).default_width(400).build();
            let b = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(10)
                .margin_top(16).margin_bottom(16).margin_start(16).margin_end(16).build();
            b.append(&gtk::Spinner::builder().spinning(true).build());
            b.append(&gtk::Label::builder().label("Downloading message and attachments…").wrap(true).build());
            b.append(&gtk::Label::builder().label(&row.subject).ellipsize(gtk::pango::EllipsizeMode::End).build());
            let cancel = gtk::Button::builder().label("Cancel").halign(gtk::Align::End).build();
            let w = window.downgrade();
            cancel.connect_clicked(move |_| { if let Some(w) = w.upgrade() { w.close(); } });
            b.append(&cancel);
            window.set_child(Some(&b));
            window.present();
            Some(window)
        } else { None };
        let progress = progress.map(Preparing);
        self.with_complete_messages(vec![row.id], move |g, _| {
            if let Some(w) = progress.as_ref() && !w.0.get_visible() { return; }
            let now = match g.store.row(row.id) {
                Ok(Some(current)) if current.folder_id == row.folder_id && current.message_id == row.message_id => current,
                _ => {
                    drop(progress);
                    return g.set_status("The original message is no longer available.", true);
                }
            };
            g.with_row_raw(now, Load::Complete, move |g, row, account, raw| {
                if let Some(w) = progress && !w.0.get_visible() { return; }
                if mode == "scheduled" && !matches!(row.draft_schedule, Some(thurn_core::compose::DraftSchedule::Scheduled(_))) {
                    return g.set_status("The schedule changed. Reopen Scheduled Messages.", true);
                }
                if mode == "forward" {
                    if let Some(sender) = g.mail_account_for(Some(row.folder_id)) { g.forward_loaded(row, sender, raw); }
                    return;
                }
                g.compose_loaded(&mode, row, account, raw);
            });
        });
    }

    fn compose_loaded(self: &Rc<Self>, mode: &str, row: store::Row, account: String, raw: Vec<u8>) {
        use thurn_core::compose::Draft;
        if mode == "send-again" {
            let sent = self.store.folder_special(row.folder_id).ok().flatten().as_deref() == Some("sent");
            let mine = mail_parser::MessageParser::default().parse_headers(&raw)
                .and_then(|m| m.from().and_then(|a| a.first()).and_then(|a| a.address()).map(str::to_string))
                .is_some_and(|a| self.cfg().accounts.iter().any(|x| x.is_me(&a)));
            if !sent && !mine { return self.set_status("Send Again is for messages you sent (Edit as New works on any)", false); }
        }
        let is_draft = self.store.folder_special(row.folder_id).ok().flatten().as_deref() == Some("drafts");
        if is_draft && matches!(mode, "edit" | "scheduled" | "send-again") {
            let g = self.clone();
            let edit = move |reviewed| {
                match thurn_core::send::outbox::open_draft(&g.store, &g.cfg(), &g.paths, &account, row.id, &raw, reviewed) {
                    Ok(draft) => {
                        let editor = compose::Compose::open(&g, draft, None, None);
                        if row.draft_schedule.is_some() {
                            editor.say("Automatic delivery is on hold. Use Send Later to schedule this draft.", false);
                        }
                        g.reload_rows();
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            };
            if row.draft_schedule == Some(thurn_core::compose::DraftSchedule::Uncertain) {
                confirm(self.window.upcast_ref(), "Release this draft for editing?",
                    "Delivery was not confirmed. Check Sent and the outgoing server before sending another copy.",
                    "Release Draft", move || edit(true));
            } else {
                edit(false);
            }
            return;
        }
        let draft = match mode {
            "forward-attached" => Draft::forward_attached(&self.cfg(), &account, &raw),
            _ => Draft::edit_as_new(&self.cfg(), &account, &raw, false),
        };
        match draft {
            Ok(d) if mode == "template" => {
                let files = d.attachments.len() + d.carried.len() + d.unresolved.len();
                let recipients = d.recipients().join(", ");
                let detail = format!("From {} ({})\nRecipients including Cc and Bcc: {}\nAttachments: {files}",
                    d.from, self.account_label(&d.account), if recipients.is_empty() { "None" } else { &recipients });
                let weak = self.weak.clone();
                confirm(self.window.upcast_ref(), "Create a message from this template?", &detail, "Create Message", move || {
                    if let Some(g) = weak.upgrade() { compose::Compose::open(&g, d, None, None); }
                });
            }
            Ok(d) => {
                let editor = compose::Compose::open(self, d, None, None);
                if mode != "forward-attached" { editor.say("New copy. The original message is unchanged.", false); }
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    /// Preserve the message content while selecting new envelope recipients.
    pub(crate) fn redirect_dialog(self: &Rc<Self>) {
        self.with_selected_raw(|g,row,account,raw| g.redirect_loaded(row,account,raw));
    }

    fn redirect_loaded(self: &Rc<Self>, row: store::Row, account: String, raw: Vec<u8>) {
        let g = Rc::downgrade(self);
        let label = format!("Redirect “{}” with the original sender. Replies go to that sender. Redirect to", row.subject);
        ask_text(self.window.upcast_ref(), "Redirect", &label, "", "Redirect", move |to| {
            let Some(g) = g.upgrade() else { return };
            let addrs = thurn_core::compose::parse_addrs(&to);
            match thurn_core::compose::redirect(&g.cfg(), &account, &raw, addrs) {
                Ok((acct, built)) => {
                    g.engine.send(&acct, Cmd::Transmit(Box::new(built)));
                    g.set_status("redirecting…", false);
                }
                Err(e) => g.set_status(&format!("{e:#}"), true),
            }
        });
    }

    // Finish pending downloads before opening a file dialog. Hold only IDs
    // until the user has selected the destination.
    fn with_complete_messages(&self, ids: Vec<i64>, done: impl FnOnce(&Gui, Vec<i64>) + 'static) {
        if ids.len() == 1 && ids[0] < 0 { return done(self, ids); }
        if ids.is_empty() { return self.set_status("Select a message first", false); }
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let Some(g) = weak.upgrade() else { return };
            let result = async {
                for batch in ids.chunks(crate::bulk::BATCH) {
                    let mut accounts = std::collections::HashSet::new();
                    for (&id, meta) in batch.iter().zip(g.store.selection_meta(batch,None)?) {
                        if !meta.complete {
                            let acct = g.account_of(meta.folder).ok_or_else(|| anyhow::anyhow!("Account unavailable"))?;
                            g.engine.send(&acct, Cmd::Complete(id));
                            accounts.insert(acct);
                        }
                    }
                    if !accounts.is_empty() {
                        g.set_status("Downloading complete messages…", false);
                        g.wait_for_batch(accounts).await?;
                        anyhow::ensure!(g.store.selection_meta(batch,None)?.iter().all(|m| m.complete),
                            "Some messages could not be downloaded. Try again when connected.");
                    }
                    if ids.len() > crate::bulk::BATCH { glib::timeout_future(std::time::Duration::from_millis(1)).await; }
                }
                Ok::<_,anyhow::Error>(())
            }.await;
            match result {
                Ok(()) => done(&g,ids),
                Err(e) => g.set_status(&format!("{e:#}"),true),
            }
        });
    }

    pub(crate) fn output_selected(&self, output: Output) {
        let ids = self.selected_ids(false);
        if ids.is_empty() { return self.set_status("Select a message first", false); }
        let subject = self.list.selected().map(|row| row.subject).unwrap_or_else(|| "Messages".into());
        self.output_messages(self.window.upcast_ref(), ids, subject, output);
    }

    // Freeze the target before opening a dialog. A standalone reader can show
    // a message that is no longer in the main window's folder or selection.
    pub(crate) fn output_messages(&self, parent: &gtk::Window, ids: Vec<i64>, subject: String, output: Output) {
        if ids.is_empty() { return; }
        if matches!(output, Output::Eml) {
            let window = parent.downgrade();
            return self.with_complete_messages(ids, move |g, ids| {
                if let Some(parent) = window.upgrade().filter(|w| w.get_visible()) {
                    g.save_complete_messages(&parent, ids, &subject);
                }
            });
        }
        let pdf = matches!(output, Output::Pdf);
        let action = if pdf { "Export as PDF" } else { "Print" };
        let scope = if ids.len() == 1 { "this message".to_owned() } else { format!("{} messages", ids.len()) };
        let (weak, window) = (self.weak.clone(), parent.downgrade());
        confirm(parent, &format!("{action} — {scope}?"),
            "Plain text with From, To, Cc, Date and Subject. Attachments and HTML formatting are omitted.",
            if pdf { "Choose File…" } else { "Print…" }, move || {
                let (Some(g), Some(parent)) = (weak.upgrade(), window.upgrade()) else { return };
                if !pdf { return g.print_messages(&parent, ids, None); }
                let name: String = subject.chars().take(60).map(|c| if c.is_alphanumeric() || c == ' ' { c } else { '_' }).collect();
                let dialog = gtk::FileDialog::builder().title("Export as PDF").initial_name(format!("{}.pdf", name.trim())).modal(true).build();
                dialog.save(Some(&parent), gio::Cancellable::NONE, move |r| {
                    if let (Some(g), Some(parent), Some(path)) = (weak.upgrade(), window.upgrade(), r.ok().and_then(|f| f.path())) {
                        g.print_messages(&parent, ids, Some(path));
                    }
                });
            });
    }

    #[cfg(feature = "dev-shots")]
    pub(crate) fn print(&self, to_file: Option<std::path::PathBuf>) {
        self.print_messages(self.window.upcast_ref(), self.selected_ids(false), to_file);
    }

    fn print_messages(&self, parent: &gtk::Window, ids: Vec<i64>, to_file: Option<std::path::PathBuf>) {
        let window = parent.downgrade();
        self.with_complete_messages(ids, move |g,ids| {
            let external = g.files.borrow().get(&ids[0]).cloned();
            let (weak,paths) = (g.weak.clone(), g.paths.clone());
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || -> anyhow::Result<_> {
                    let store = store::Store::open_reader(&paths)?;
                    let mut pages = Vec::new();
                    let mut skipped = false;
                    for id in ids {
                        let raw = match &external {
                            Some(raw) => raw.clone(),
                            None => Arc::new(store.load_complete_body(id)?.ok_or_else(|| anyhow::anyhow!("Message unavailable"))?),
                        };
                        let o = thurn_core::crypto::open_quiet(&raw);
                        if o.report.locked || o.report.decrypt_error.is_some() {
                            skipped = true;
                            continue;
                        }
                        let display = o.display.as_deref().unwrap_or(&raw);
                        pages.push(print_message(display));
                    }
                    Ok((pages,skipped))
                }).await;
                let Some(g) = weak.upgrade() else { return };
                let (pages,skipped) = match result {
                    Ok(Ok(output)) => output,
                    Ok(Err(e)) => return g.set_status(&format!("{e:#}"),true),
                    Err(_) => return g.set_status("Could not prepare messages for printing",true),
                };
                if skipped { g.set_status("Encrypted messages that can't be read were left out", true); }
                if pages.is_empty() { return; }
                if let Some(parent) = window.upgrade().filter(|w| w.get_visible()) { print_text(pages, &parent, to_file); }
            });
        });
    }

    fn save_complete_messages(&self, parent: &gtk::Window, ids: Vec<i64>, subject: &str) {
        let name = |subject: &str| {
            let n: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
            if n.trim().is_empty() { "message".to_string() } else { n.trim().to_string() }
        };
        let status = self.status.clone();
        if ids.len() == 1 {
            let paths = self.paths.clone();
            let id = ids[0];
            let external = self.files.borrow().get(&id).cloned();
            let d = gtk::FileDialog::builder().title(EML_TITLE).initial_name(format!("{}.eml", name(subject))).build();
            d.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
            d.save(Some(parent), None::<&gio::Cancellable>, move |f| {
                if let Ok(f) = f
                    && let Some(p) = f.path()
                {
                    save_message(status, p, move || match external {
                        Some(raw) => Ok(raw),
                        None => store::Store::open_reader(&paths)?.load_complete_body(id)?
                            .map(Arc::new).ok_or_else(|| anyhow::anyhow!("Message unavailable")),
                    });
                }
            });
            return;
        }
        let d = gtk::FileDialog::builder().title(format!("Save {} Original EML Files with All Headers and Attachments", ids.len())).build();
        d.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
        let paths = self.paths.clone();
        d.select_folder(Some(parent), None::<&gio::Cancellable>, move |f| {
            let Some(dir) = f.ok().and_then(|f| f.path()) else { return };
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || -> anyhow::Result<()> {
                    let mut suffixes = std::collections::HashMap::new();
                    let store = store::Store::open_reader(&paths)?;
                    for batch in ids.chunks(crate::bulk::BATCH) {
                        for row in store.selected_rows(batch)? {
                            let raw = store.load_complete_body(row.id)?.ok_or_else(|| anyhow::anyhow!("Message unavailable"))?;
                            let base = name(&row.subject);
                            export_eml(&dir, &base, &raw, &mut suffixes)?;
                        }
                    }
                    Ok(())
                }).await;
                match result {
                    Ok(Ok(())) => status.set_text("Messages saved"),
                    Ok(Err(e)) => status.set_text(&format!("Save interrupted: {e:#}")),
                    Err(_) => status.set_text("Save interrupted"),
                }
            });
        });
    }
}

fn print_message(raw: &[u8]) -> String {
    use thurn_render::address_list;
    let message = mail_parser::MessageParser::default().parse_headers(raw);
    let m = message.as_ref();
    let mut text = String::new();
    for (name, value) in [
        ("From", address_list(m.and_then(|m| m.from()))),
        ("To", address_list(m.and_then(|m| m.to()))),
        ("Cc", address_list(m.and_then(|m| m.cc()))),
        ("Date", m.and_then(|m| m.date()).map(|d| d.to_rfc822()).unwrap_or_default()),
        ("Subject", m.and_then(|m| m.subject()).unwrap_or("").to_string()),
    ] {
        if !value.is_empty() { text.push_str(&format!("{name}: {value}\n")); }
    }
    text.push('\n');
    text.push_str(&thurn_render::quotable_text(raw));
    text
}

// Paginate the actual wrapped lines. Keep the layout so page boundaries never
// split a glyph or cause the following page to reflow. Each message starts fresh.
fn paginate(layout: &gtk::pango::Layout, height: i32) -> Vec<(i32, i32)> {
    let mut lines = layout.iter();
    let mut pages = vec![];
    let mut start = 0;
    loop {
        let (top, bottom) = lines.line_yrange();
        if top > start && bottom - start > height {
            pages.push((start, top));
            start = top;
        }
        if !lines.next_line() {
            pages.push((start, bottom));
            return pages;
        }
    }
}

pub(crate) fn print_text(documents: Vec<String>, parent: &gtk::Window, to_file: Option<std::path::PathBuf>) {
    use gtk::pango;
    let scale = f64::from(pango::SCALE);
    let pages = Rc::new(RefCell::new(Vec::new()));
    let op = gtk::PrintOperation::new();
    let setup = gtk::PageSetup::new();
    setup.set_orientation(gtk::PageOrientation::Portrait);
    op.set_default_page_setup(Some(&setup));
    let prepared = pages.clone();
    op.connect_begin_print(move |op, ctx| {
        let mut pages = prepared.borrow_mut();
        pages.clear();
        for doc in &documents {
            let layout = ctx.create_pango_layout();
            layout.set_font_description(Some(&pango::FontDescription::from_string("Sans 10")));
            layout.set_width((ctx.width() * scale) as i32);
            layout.set_wrap(pango::WrapMode::WordChar);
            layout.set_text(&doc.replace('\0', "�"));
            for (top, bottom) in paginate(&layout, (ctx.height() * scale) as i32) {
                pages.push((layout.clone(), f64::from(top) / scale, f64::from(bottom - top) / scale));
            }
        }
        op.set_n_pages(pages.len() as i32);
    });
    op.connect_draw_page(move |_, ctx, n| {
        let pages = pages.borrow();
        let Some((layout, top, height)) = pages.get(n as usize) else { return };
        let cr = ctx.cairo_context();
        cr.rectangle(0., 0., ctx.width(), *height);
        cr.clip();
        cr.move_to(0., -*top);
        pangocairo::functions::show_layout(&cr, layout);
    });
    if let Some(path) = to_file {
        op.set_export_filename(path);
        if let Err(e) = op.run(gtk::PrintOperationAction::Export, Some(parent)) {
            log::warn!("PDF export: {e}");
        }
    } else {
        // GTK can run a nested main loop for the dialog. Leave the GLib
        // future that prepared the mail before another future can be polled.
        let parent = parent.downgrade();
        glib::idle_add_local_once(move || {
            let Some(parent) = parent.upgrade() else { return };
            if let Err(e) = op.run(gtk::PrintOperationAction::PrintDialog, Some(&parent)) {
                log::warn!("print: {e}");
            }
        });
    }
}

#[test]
fn print_decodes_headers_and_paginates_wrapped_lines() {
    use gtk::pango;
    use gtk::pango::prelude::FontMapExt;
    let raw = b"Subject: =?utf-8?Q?Test_=C3=A9?=\r\nContent-Type: text/plain\r\n\r\n<script>hidden()</script>Body\r\n";
    let text = print_message(raw);
    assert!(text.contains("Subject: Test é") && text.contains("Body") && !text.contains("hidden()"));
    let layout = pango::Layout::new(&pangocairo::FontMap::default().create_context());
    layout.set_width(100 * pango::SCALE);
    layout.set_wrap(pango::WrapMode::WordChar);
    layout.set_text(&"wrapped ".repeat(40));
    let pages = paginate(&layout, 60 * pango::SCALE);
    assert!(pages.len() > 1 && pages[0].0 == 0);
    assert!(pages.windows(2).all(|p| p[0].1 == p[1].0));
    assert_eq!(pages.last().unwrap().1, layout.size().1);
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires isolated GTK without a print portal"]
fn cancel_print_dialog_during_async_work() -> anyhow::Result<()> {
    gtk::init()?;
    let window = gtk::Window::new();
    window.present();
    let parent = window.clone();
    glib::spawn_future_local(async move {
        print_text(vec!["Test".into()], &parent, None);
    });
    // Simulate another GLib task waking while the print dialog is active.
    let cancelled = Rc::new(std::cell::Cell::new(false));
    let done = cancelled.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(20), move || {
        let Some(dialog) = gtk::Window::list_toplevels().into_iter()
            .filter_map(|w| w.downcast::<gtk::PrintUnixDialog>().ok()).find(|d| d.is_visible())
        else { return glib::ControlFlow::Continue };
        let done = done.clone();
        glib::spawn_future_local(async move {
            dialog.close();
            done.set(true);
        });
        glib::ControlFlow::Break
    });
    crate::live::tests::wait(|| cancelled.get());
    window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn print_exports_portrait_pages() -> anyhow::Result<()> {
    gtk::init()?;
    let file = std::path::PathBuf::from(std::env::var_os("THURN_HOME").unwrap()).join("portrait-test.pdf");
    assert!(!file.exists());
    let window = gtk::Window::new();
    let text = print_message(format!(
        "Subject: Example\r\nContent-Type: text/plain\r\n\r\nTax season\r\n{}\r\nFind out when",
        "&#8199;&#847;".repeat(150)
    ).as_bytes());
    assert!(!text.contains("&#") && text.contains("Find out when"));
    print_text(vec![text, "Agenda".into()], &window, Some(file.clone()));
    window.close();
    // Cairo can compress the PDF page dictionaries, including the MediaBox.
    let info = std::process::Command::new("pdfinfo")
        .env("LC_ALL", "C")
        .args(["-f", "1", "-l", "2"]).arg(&file).output();
    std::fs::remove_file(file)?;
    let info = info?;
    assert!(info.status.success(), "{}", String::from_utf8_lossy(&info.stderr));
    let pdf = String::from_utf8(info.stdout)?;
    let mut sizes = pdf.lines().filter_map(|line| line.split_once(" size:"));
    for _ in 0..2 {
        let (_, size) = sizes.next().expect("missing PDF page");
        let mut dims = size.split_whitespace();
        let width = dims.next().unwrap().parse::<f64>()?;
        let height = dims.nth(1).unwrap().parse::<f64>()?;
        assert!(width < height, "expected portrait page: {size}");
    }
    Ok(())
}
