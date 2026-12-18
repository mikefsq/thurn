//! Menu actions for folder maintenance, navigation, message source, printing,
//! forwarding, redirection, and draft editing.

use crate::{Gui, compose};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use thurn_core::actions::FolderOp;
use thurn_core::store::{self, Folder};
use thurn_core::sync::Cmd;
use std::cell::RefCell;
use std::rc::Rc;

/// A small window asking for one line of text. `done` gets it on OK.
pub fn ask_text(parent: &gtk::Window, title: &str, label: &str, initial: &str, ok: &str, done: impl Fn(String) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    b.set_margin_start(12);
    b.set_margin_end(12);
    b.set_margin_top(12);
    b.set_margin_bottom(12);
    b.append(&gtk::Label::builder().label(label).xalign(0.0).wrap(true).build());
    let entry = gtk::Entry::builder().text(initial).activates_default(true).build();
    b.append(&entry);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let go = gtk::Button::with_label(ok);
    go.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&go);
    b.append(&buttons);
    dlg.set_child(Some(&b));
    dlg.set_default_widget(Some(&go));
    let d = dlg.clone();
    cancel.connect_clicked(move |_| d.close());
    let (d, e) = (dlg.clone(), entry.clone());
    let done = Rc::new(done);
    go.connect_clicked(move |_| {
        let t = e.text().trim().to_string();
        if !t.is_empty() {
            d.close();
            done(t);
        }
    });
    let keys = gtk::EventControllerKey::new();
    let d = dlg.clone();
    keys.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dlg.add_controller(keys);
    dlg.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

pub async fn confirm_unscanned(parent: &gtk::Window, name: &str, action: &str) -> bool {
    let proceed = format!("{action} Anyway");
    let dialog = gtk::AlertDialog::builder().message(format!("{action} {name}?"))
        .detail(thurn_core::filters::UNSCANNED_WARNING).buttons(["Cancel", &proceed])
        .cancel_button(0).default_button(0).modal(true).build();
    dialog.choose_future(Some(parent)).await == Ok(1)
}

/// Run the callback only after confirmation of an irreversible action.
pub fn confirm(parent: &gtk::Window, message: &str, detail: &str, yes: &str, done: impl FnOnce() + 'static) {
    let d = gtk::AlertDialog::builder().message(message).detail(detail).buttons(["Cancel", yes]).cancel_button(0).default_button(0).modal(true).build();
    d.choose(Some(parent), None::<&gio::Cancellable>, move |r| {
        if r == Ok(1) {
            done();
        }
    });
}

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

impl Gui {
    /// The folder a folder command is about: the one selected in the folder
    /// pane (a right click selects it first).
    pub(crate) fn command_folder(&self) -> Option<Folder> {
        let id = self.folders.selected().and_then(|n| n.folder)?;
        self.store.folders().ok()?.into_iter().find(|f| f.id == id)
    }

    fn folder_cmd(&self, account: &str, op: FolderOp) {
        self.engine.send(account, Cmd::Folder(op));
        self.set_status("working on the folder…", false);
    }

    pub(crate) fn folder_new(self: &Rc<Self>) {
        let parent = self.command_folder();
        let (account, parent_name) = match &parent {
            Some(f) => (f.account.clone(), Some(f.name.clone())),
            None => { let Some(account) = self.mail_account(None) else { return }; (account, None) },
        };
        let label = self.account_label(&account);
        let inside = parent_name.as_deref().map(|p| format!("A new folder inside {p} ({label}):")).unwrap_or_else(|| format!("A new folder in {label}:"));
        let g = Rc::downgrade(self);
        ask_text(self.window.upcast_ref(), "New Folder", &inside, "", "Create", move |name| {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&account, FolderOp::Create { parent: parent_name.clone(), name });
            }
        });
    }

    pub(crate) fn folder_rename(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        let delim = f.delim.clone().unwrap_or_else(|| "/".into());
        let leaf = f.name.rsplit(delim.as_str()).next().unwrap_or(&f.name).to_string();
        let g = Rc::downgrade(self);
        ask_text(self.window.upcast_ref(), "Rename Folder", &format!("New name for {} ({}):", f.name, self.account_label(&f.account)), &leaf, "Rename", move |name| {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Rename { folder: f.name.clone(), name });
            }
        });
    }

    pub(crate) fn folder_delete(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        let g = Rc::downgrade(self);
        let detail = if self.cfg().local.iter().any(|l| l.name == f.account) {
            "The local folder must be empty before it can be removed.".to_owned()
        } else { format!("{} and the {} messages in it are deleted on the server. This can't be undone.", f.name, f.total) };
        confirm(self.window.upcast_ref(), &format!("Delete the folder {}?", f.name), &detail, "Delete Folder", move || {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Delete { folder: f.name.clone() });
            }
        });
    }

    /// Empty Trash / Empty Spam: the folder right-clicked if it's one of
    /// those, else `role` of the selected account.
    pub(crate) fn folder_empty(self: &Rc<Self>, role: Option<&str>) {
        let f = match (self.command_folder(), role) {
            (Some(f), None) => Some(f),
            (Some(f), Some(r)) => {
                let (_, name) = self.store.special_folder(&f.account, r).ok().flatten().unwrap_or_default();
                self.store.folders().ok().and_then(|all| all.into_iter().find(|x| x.account == f.account && x.name == name))
            }
            (None, _) => None,
        };
        let Some(f) = f else { return self.set_status("no such folder in this account", false) };
        if !matches!(f.special.as_deref(), Some("trash" | "junk")) {
            return self.set_status("only Trash and Spam can be emptied", false);
        }
        let g = Rc::downgrade(self);
        let detail = format!("Permanently delete {} messages from {} ({})?", f.total, f.name, self.account_label(&f.account));
        confirm(self.window.upcast_ref(), &format!("Empty {}?", f.name), &detail, "Empty", move || {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Empty { folder: f.name.clone() });
            }
        });
    }

    pub(crate) fn folder_mark_read(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        let (weak, paths, cfg) = (Rc::downgrade(self), self.paths.clone(), self.cfg());
        self.set_status("Marking folder read…", false);
        glib::spawn_future_local(async move {
            let name = f.name.clone();
            let result = gio::spawn_blocking(move || {
                let store = store::Store::open(&paths)?;
                thurn_core::actions::mark_folder_read(&store, &paths, &cfg, &f.account, &name)
            }).await;
            let Some(g) = weak.upgrade() else { return };
            match result {
                Ok(Ok(n)) => {
                    g.set_status(&format!("{}: {n} marked read", f.name), false);
                    g.engine.sync_now();
                }
                Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
                Err(_) => g.set_status("Could not mark the folder read", true),
            }
            g.reload_folders();
            g.refresh_rows();
        });
    }

    fn with_selected_raw(&self, then: impl FnOnce(&Rc<Gui>, store::Row, String, Vec<u8>) + 'static) {
        let Some(row) = self.list.selected() else { return self.set_status("select one message first", false) };
        let Some(account) = self.account_of(row.folder_id) else { return };
        let (weak, paths, id) = (self.weak.clone(), self.paths.clone(), row.id);
        glib::spawn_future_local(async move {
            let raw = gio::spawn_blocking(move || {
                let timer = crate::profile::Timer::start();
                let raw = store::Store::open_reader(&paths)?.load_body(id)?;
                timer.record("gtk_load_message", raw.as_ref().map_or(0, Vec::len));
                anyhow::Ok(raw)
            }).await;
            let Some(g) = weak.upgrade().filter(|g| g.list.selected().is_some_and(|r| r.id == id)) else { return };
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
        self.with_selected_raw(move |g, row, _, raw| g.source_window(row, raw, headers_only));
    }

    fn source_window(&self, row: store::Row, raw: Vec<u8>, headers_only: bool) {
        let timer = crate::profile::Timer::start();
        const MAX: usize = 2 * 1024 * 1024;
        let text = String::from_utf8_lossy(&raw[..raw.len().min(MAX)]).replace("\r\n", "\n").replace('\0', "�");
        let shown = if headers_only { text.split("\n\n").next().unwrap_or("") } else { &text };
        let win = gtk::Window::builder()
            .title(format!("{} — {}", if headers_only { "Headers" } else { "Source" }, row.subject))
            .transient_for(&self.window)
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
        let save = gtk::Button::with_label("Save As…");
        bar.append(&find);
        bar.append(&save);
        if raw.len() > MAX && shown.len() == text.len() {
            bar.append(&gtk::Label::new(Some("Showing the first 2 MiB. Save As keeps the full source.")));
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        b.append(&bar);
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
        let (w, subject, raw) = (win.downgrade(), row.subject, std::sync::Arc::new(raw));
        let self_status = self.status.clone();
        save.connect_clicked(move |_| {
            let name: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
            let d = gtk::FileDialog::builder().title("Save Message").initial_name(format!("{}.eml", name.trim())).build();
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
            None if self.opening_visible.get() => self.set_status("Loading more messages…", false),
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
        #[cfg(has_html_view)]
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
        let mode = mode.to_owned();
        self.with_selected_raw(move |g, row, account, raw| g.compose_loaded(&mode, row, account, raw));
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
        if self.store.is_partial(row.id).unwrap_or(false) {
            self.engine.send(&account, Cmd::Complete(row.id));
            self.set_status("downloading the attachments first — try again in a moment", false);
            return;
        }
        let is_draft = self.store.folder_special(row.folder_id).ok().flatten().as_deref() == Some("drafts");
        if is_draft && mode != "forward-attached" {
            let g = self.clone();
            let edit = move |reviewed| {
                match g.store.open_draft(&g.cfg(), &g.paths, &account, row.id, &raw, reviewed) {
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
            Ok(d) => { compose::Compose::open(self, d, None, None); }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    /// Preserve the message content while selecting new envelope recipients.
    pub(crate) fn redirect_dialog(self: &Rc<Self>) {
        self.with_selected_raw(|g,row,account,raw| g.redirect_loaded(row,account,raw));
    }

    fn redirect_loaded(self: &Rc<Self>, row: store::Row, account: String, raw: Vec<u8>) {
        let g = Rc::downgrade(self);
        let label = format!("Send “{}” on unchanged to (replies will go to its sender):", row.subject);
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
    fn with_complete_messages(&self, done: impl FnOnce(&Gui, Vec<i64>) + 'static) {
        let ids = self.selected_ids(false);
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

    pub(crate) fn print(&self, to_file: Option<std::path::PathBuf>) {
        self.with_complete_messages(move |g,ids| {
            let (weak,paths) = (g.weak.clone(), g.paths.clone());
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || -> anyhow::Result<_> {
                    let store = store::Store::open_reader(&paths)?;
                    let mut pages = String::new();
                    let mut skipped = false;
                    for id in ids {
                        let raw = store.load_complete_body(id)?.ok_or_else(|| anyhow::anyhow!("Message unavailable"))?;
                        let o = thurn_core::crypto::open_quiet(&raw);
                        if o.report.locked || o.report.decrypt_error.is_some() {
                            skipped = true;
                            continue;
                        }
                        let display = o.display.as_deref().unwrap_or(&raw);
                        #[cfg(has_webkit)]
                        if crate::html_enabled() {
                            pages.push_str(&thurn_render::browser::print_page(display));
                            continue;
                        }
                        append_print_text(&mut pages,display);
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
                #[cfg(has_webkit)]
                if crate::html_enabled() {
                    return crate::htmlview::HtmlView::print(&thurn_render::browser::print_document(&pages),g.window.upcast_ref(),to_file);
                }
                print_text(pages,g.window.upcast_ref(),to_file);
            });
        });
    }

    pub(crate) fn save_messages(&self) {
        self.with_complete_messages(Self::save_complete_messages);
    }

    fn save_complete_messages(&self, ids: Vec<i64>) {
        let name = |subject: &str| {
            let n: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
            if n.trim().is_empty() { "message".to_string() } else { n.trim().to_string() }
        };
        let status = self.status.clone();
        if ids.len() == 1 {
            let paths = self.paths.clone();
            let Ok(Some(row)) = self.store.row(ids[0]) else {
                return self.set_status("Message unavailable",true);
            };
            let d = gtk::FileDialog::builder().title("Save Message").initial_name(format!("{}.eml", name(&row.subject))).build();
            d.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
            d.save(Some(&self.window), None::<&gio::Cancellable>, move |f| {
                if let Ok(f) = f
                    && let Some(p) = f.path()
                {
                    save_message(status, p, move || store::Store::open_reader(&paths)?
                        .load_complete_body(row.id)?.map(std::sync::Arc::new).ok_or_else(|| anyhow::anyhow!("Message unavailable")));
                }
            });
            return;
        }
        let d = gtk::FileDialog::builder().title(format!("Save {} Messages In", ids.len())).build();
        d.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
        let paths = self.paths.clone();
        d.select_folder(Some(&self.window), None::<&gio::Cancellable>, move |f| {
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

    /// List templates across all accounts and open the selection as a new composition.
    pub(crate) fn template_dialog(self: &Rc<Self>) {
        let mut items: Vec<(i64, String, String)> = vec![];
        for f in self.store.folders().unwrap_or_default().into_iter().filter(|f| f.special.as_deref() == Some("templates")) {
            for (id, _) in self.store.uids_in(f.id).unwrap_or_default() {
                if let Ok(Some(r)) = self.store.row(id) {
                    items.push((id, f.account.clone(), r.subject));
                }
            }
        }
        if items.is_empty() {
            return self.set_status("no templates yet: write a message and choose Save as Template", false);
        }
        items.sort_by(|a, b| a.2.to_lowercase().cmp(&b.2.to_lowercase()));
        let dlg = gtk::Window::builder().title("New Message from Template").transient_for(&self.window).modal(true).default_width(460).default_height(360).build();
        let list = gtk::ListBox::new();
        for (id, acct, subject) in &items {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::builder().label(if subject.is_empty() { "(no subject)" } else { subject }).xalign(0.0).hexpand(true).build());
            row.append(&gtk::Label::builder().label(acct).css_classes(["dim"]).build());
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&row));
            r.set_widget_name(&id.to_string());
            list.append(&r);
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let go = gtk::Button::with_label("Write");
        go.add_css_class("suggested-action");
        go.set_halign(gtk::Align::End);
        b.append(&go);
        dlg.set_child(Some(&b));
        let choose = {
            let (g, d, l) = (Rc::downgrade(self), dlg.clone(), list.clone());
            Rc::new(move || {
                let (Some(g), Some(r)) = (g.upgrade(), l.selected_row()) else { return };
                let Ok(id) = r.widget_name().parse::<i64>() else { return };
                d.close();
                g.new_from_template(id);
            })
        };
        let c = choose.clone();
        list.connect_row_activated(move |_, _| c());
        go.connect_clicked(move |_| choose());
        if let Some(r) = list.row_at_index(0) {
            list.select_row(Some(&r));
        }
        dlg.present();
    }

    /// A new message from a template (its recipients, subject, text and attachments).
    pub(crate) fn new_from_template(self: &Rc<Self>, id: i64) {
        let Some(account) = self.store.account_of(id).ok().flatten() else { return };
        let Some(raw) = self.store.load_body(id).ok().flatten() else {
            self.engine.send(&account, Cmd::FetchBody(id));
            return self.set_status("the template is still downloading — try again in a moment", false);
        };
        match thurn_core::compose::Draft::edit_as_new(&self.cfg(), &account, &raw, false) {
            Ok(d) => {
                compose::Compose::open(self, d, None, None);
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    /// Edit server subscriptions used by the subscribed-folders view and sync.
    pub(crate) fn subscriptions_dialog(self: &Rc<Self>) {
        let account = match self.command_folder() {
            Some(f) => f.account,
            None => match self.folders.selected().and_then(|n| n.key.first().cloned()) {
                Some(a) => a,
                None => return self.set_status("choose an account (or one of its folders) first", false),
            },
        };
        let Ok(acct) = self.cfg().account(&account).cloned() else { return };
        let dlg = gtk::Window::builder()
            .title(format!("Subscriptions — {}", self.account_label(&account)))
            .transient_for(&self.window)
            .modal(true)
            .default_width(460)
            .default_height(560)
            .build();
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(10);
        b.set_margin_end(10);
        b.set_margin_top(10);
        b.set_margin_bottom(10);
        let filter = gtk::SearchEntry::builder().placeholder_text("Filter folders").build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let loading = gtk::Label::builder().label("Asking the server for its folders…").css_classes(["dim"]).vexpand(true).build();
        let only = gtk::CheckButton::with_label("Show and sync only subscribed folders");
        only.set_active(true);
        let note = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["dim"]).build();
        note.set_text("Subscriptions are kept on the server, for every mail program. Folders left out are dropped from thurn's index; the mail stays on the server.");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let apply = gtk::Button::with_label("Apply");
        apply.add_css_class("suggested-action");
        apply.set_sensitive(false);
        buttons.append(&cancel);
        buttons.append(&apply);
        b.append(&filter);
        b.append(&loading);
        let scroll = gtk::ScrolledWindow::builder().child(&list).vexpand(true).visible(false).build();
        b.append(&scroll);
        b.append(&only);
        b.append(&note);
        b.append(&buttons);
        dlg.set_child(Some(&b));
        let d = dlg.clone();
        cancel.connect_clicked(move |_| d.close());

        let rows: Rc<RefCell<Vec<(thurn_core::actions::ServerFolder, gtk::CheckButton)>>> = Default::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let (a2, p2) = (acct.clone(), self.paths.clone());
        std::thread::spawn(move || {
            let _ = tx.send(thurn_core::send::block_on(thurn_core::actions::server_folders(&a2, &p2)).map_err(|e| format!("{e:#}")));
        });
        let (l2, r2, s2, ld, ap, only2) = (list.clone(), rows.clone(), scroll.clone(), loading.clone(), apply.clone(), only.clone());
        let was_only = thurn_core::actions::subscribed_only(&self.store, &account);
        only2.set_active(was_only);
        glib::timeout_add_local(std::time::Duration::from_millis(150), move || match rx.try_recv() {
            Ok(Ok(folders)) => {
                for f in folders {
                    let depth = f.delim.as_deref().map_or(0, |d| f.name.matches(d).count());
                    let leaf = f.delim.as_deref().and_then(|d| f.name.rsplit(d).next()).unwrap_or(&f.name).to_string();
                    let check = gtk::CheckButton::with_label(&leaf);
                    check.set_active(f.subscribed);
                    check.set_margin_start(16 * depth as i32);
                    check.set_tooltip_text(Some(&f.name));
                    if f.name.eq_ignore_ascii_case("INBOX") {
                        check.set_sensitive(false);
                    }
                    let row = gtk::ListBoxRow::new();
                    row.set_child(Some(&check));
                    row.set_widget_name(&f.name.to_lowercase());
                    l2.append(&row);
                    r2.borrow_mut().push((f, check));
                }
                ld.set_visible(false);
                s2.set_visible(true);
                ap.set_sensitive(true);
                glib::ControlFlow::Break
            }
            Ok(Err(e)) => {
                ld.set_text(&format!("No response from the server: {e}"));
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(_) => glib::ControlFlow::Break,
        });
        let l3 = list.clone();
        filter.connect_search_changed(move |f| {
            let q = f.text().to_lowercase();
            l3.set_filter_func(move |r| q.is_empty() || r.widget_name().contains(&q));
        });

        let (g, d) = (Rc::downgrade(self), dlg.clone());
        apply.connect_clicked(move |btn| {
            let Some(g) = g.upgrade() else { return };
            let changes: Vec<(thurn_core::actions::ServerFolder, bool)> =
                rows.borrow().iter().filter(|(f, c)| c.is_active() != f.subscribed).map(|(f, c)| (f.clone(), c.is_active())).collect();
            let only_now = only.is_active();
            btn.set_sensitive(false);
            let (tx, rx) = std::sync::mpsc::channel();
            let (a3, p3) = (acct.clone(), g.paths.clone());
            std::thread::spawn(move || {
                let _ = tx.send(thurn_core::send::block_on(thurn_core::actions::set_subscriptions(&a3, &p3, &changes)).map_err(|e| format!("{e:#}")));
            });
            let (g2, d2, account) = (Rc::downgrade(&g), d.clone(), acct.name.clone());
            glib::timeout_add_local(std::time::Duration::from_millis(150), move || match rx.try_recv() {
                Ok(r) => {
                    let Some(g) = g2.upgrade() else { return glib::ControlFlow::Break };
                    match r {
                        Ok(()) => {
                            let _ = thurn_core::actions::set_subscribed_only(&g.store, &account, only_now);
                            g.engine.sync_now();
                            g.set_status(&format!("{account}: subscriptions saved"), false);
                            d2.close();
                        }
                        Err(e) => g.set_status(&format!("subscriptions: {e}"), true),
                    }
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(_) => glib::ControlFlow::Break,
            });
        });
        dlg.present();
    }
}

/// Printing without WebKit: each message's headers and text, paginated
/// (to the printer, or straight to a PDF file).
fn append_print_text(text: &mut String, raw: &[u8]) {
    let m = mail_parser::MessageParser::default().parse_headers(raw);
    let h = |name: &str| m.as_ref().and_then(|m| m.header_raw(name)).map(|v| v.trim().to_string()).unwrap_or_default();
    for name in ["From", "To", "Cc", "Date", "Subject"] {
        let v = h(name);
        if !v.is_empty() {
            text.push_str(&format!("{name}: {v}\n"));
        }
    }
    text.push('\n');
    text.push_str(&thurn_render::render_message(raw, 90, thurn_render::Choice::Auto).rendered.plain_text());
    text.push_str("\n\n\u{c}");
}

fn print_text(text: String, parent: &gtk::Window, to_file: Option<std::path::PathBuf>) {
    let pages: Rc<RefCell<Vec<(usize, usize)>>> = Default::default();
    let op = gtk::PrintOperation::new();
    let (t1, p1) = (text.clone(), pages.clone());
    op.connect_begin_print(move |op, ctx| {
        let layout = ctx.create_pango_layout();
        layout.set_font_description(Some(&gtk::pango::FontDescription::from_string("Monospace 9")));
        layout.set_text("X");
        let line_h = layout.pixel_size().1.max(1) as f64;
        let per_page = ((ctx.height() / line_h).floor() as usize).max(1);
        let mut v = vec![];
        let lines: Vec<&str> = t1.split('\n').collect();
        let mut start = 0;
        while start < lines.len() {
            let mut end = (start + per_page).min(lines.len());
            if let Some(ff) = lines[start..end].iter().position(|l| l.contains('\u{c}')) {
                end = start + ff + 1;
            }
            v.push((start, end));
            start = end;
        }
        op.set_n_pages(v.len().max(1) as i32);
        *p1.borrow_mut() = v;
    });
    op.connect_draw_page(move |_, ctx, n| {
        let Some(&(a, b)) = pages.borrow().get(n as usize) else { return };
        let lines: Vec<&str> = text.split('\n').collect();
        let chunk = lines[a..b].join("\n").replace('\u{c}', "");
        let layout = ctx.create_pango_layout();
        layout.set_font_description(Some(&gtk::pango::FontDescription::from_string("Monospace 9")));
        layout.set_width((ctx.width() * gtk::pango::SCALE as f64) as i32);
        layout.set_wrap(gtk::pango::WrapMode::WordChar);
        layout.set_text(&chunk);
        let cr = ctx.cairo_context();
        cr.move_to(0.0, 0.0);
        pangocairo::functions::show_layout(&cr, &layout);
    });
    let r = match &to_file {
        Some(path) => {
            op.set_export_filename(path);
            op.run(gtk::PrintOperationAction::Export, Some(parent))
        }
        None => op.run(gtk::PrintOperationAction::PrintDialog, Some(parent)),
    };
    if let Err(e) = r {
        log::warn!("print: {e}");
    }
}
