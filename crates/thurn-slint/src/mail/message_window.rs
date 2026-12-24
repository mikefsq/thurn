//! Messages and conversations in their own windows.
use super::{folders, list, reader::{self, Output, Pane, same, show_source}, shell};
use crate::{Gui, ui::mail::{Cmd, MessageWindow, Shell}, windows::Frame};
use slint::{ComponentHandle, Weak};
use std::{cell::{Cell, RefCell}, path::Path, rc::Rc, sync::Arc, time::Duration};
use thurn_app::{jobs, mailbox::marks, runtime, ui_state};
use thurn_mail::actions::Target;
use thurn_store::store::{self, Row};

#[derive(Default)]
pub struct State {
    open: RefCell<Vec<Rc<Window>>>,
    /// Messages from files get the ids -1, -2, …
    files: Cell<i64>,
}

struct Window {
    frame: Rc<Frame>,
    ui: Weak<MessageWindow>,
    pane: Rc<Pane>,
    /// As it was when the window opened. A move to another folder closes the window.
    row: Row,
    /// The main list selects this message when the window comes to the front.
    follow: bool,
}

pub fn install(gui: &Rc<Gui>) {
    let c = &gui.commands;
    c.add("open-window", |g, _| if let Some(row) = list::selected_row(g) { open_message(g, row); });
    c.add("open-conversation", |g, _| if let Some(row) = list::selected_row(g) { open_conversation(g, row); });
    c.add("open-file", |g, _| {
        let g = g.clone();
        runtime::spawn(async move {
            let path = g.pick_file(g.main_frame().as_ref(), "Open Message File", &[("Messages (.eml)", &["eml"])]).await;
            if let Some(path) = path { open_eml(&g, &path); }
        });
    });
}

fn windows(gui: &Gui) -> Vec<Rc<Window>> { gui.mail.message_windows.open.borrow().clone() }

pub fn panes(gui: &Gui) -> Vec<Rc<Pane>> { windows(gui).iter().map(|w| w.pane.clone()).collect() }

pub fn open_message(gui: &Gui, row: Row) { open(gui, row, false, true, false); }
/// The message with its thread under it.
pub fn open_conversation(gui: &Gui, row: Row) { open(gui, row, true, true, false); }
/// Leaves the selection of the main list alone.
pub fn open_related(gui: &Gui, row: Row) { open(gui, row, false, false, false); }
/// Own window with the attachment list open.
pub fn open_files(gui: &Gui, row: Row) { open(gui, row, false, false, true); }

fn open(gui: &Gui, row: Row, conversation: bool, follow: bool, files: bool) {
    let Ok(ui) = MessageWindow::new() else { return };
    let gui = gui.rc();
    ui.set_heading(title(&gui, &row).into());
    let frame = gui.adopt(&ui, None, false);
    let pane = reader::attach(&gui, &frame, &ui, conversation);
    pane.files.wanted.set(files);
    // Without a reading pane this is the first time the message shows.
    let first = follow && gui.state.borrow().layout.pane == ui_state::Pane::Hidden;
    pane.arm_read.set(first && row.id >= 0 && row.flags & store::SEEN == 0);
    pane.target.replace(Some(row.clone()));
    let w = Rc::new(Window { frame: frame.clone(), ui: ui.as_weak(), pane, row, follow });
    connect(&gui, &w, &ui);
    gui.mail.message_windows.open.borrow_mut().push(w.clone());
    let (g, weak) = (gui.weak(), Rc::downgrade(&w));
    frame.on_closed(move || {
        let (Some(g), Some(w)) = (g.upgrade(), weak.upgrade()) else { return };
        w.pane.show_status("");
        let mut open = g.mail.message_windows.open.borrow_mut();
        open.retain(|o| !Rc::ptr_eq(o, &w));
        if w.row.id < 0 && !open.iter().any(|o| o.row.id == w.row.id) { g.files.borrow_mut().remove(&w.row.id); }
        // A callback of this window may be running.
        runtime::spawn(async move { drop(w); });
    });
    menu(&gui, &ui);
    w.pane.render(Duration::ZERO);
    frame.present();
}

fn connect(gui: &Rc<Gui>, w: &Rc<Window>, ui: &MessageWindow) {
    let cmd = ui.global::<Cmd>();
    let (g, weak) = (gui.weak(), Rc::downgrade(w));
    cmd.on_run(move |name, target| if let (Some(g), Some(w)) = (g.upgrade(), weak.upgrade()) { w.run(&g, &name, &target); });
    if w.row.id < 0 {
        let g = gui.weak();
        cmd.on_enabled(move |_, name| for_file(&name) && g.upgrade().is_some_and(|g| g.commands.enabled(&name)));
    }
    let (g, weak) = (gui.weak(), Rc::downgrade(w));
    ui.global::<Shell>().on_key(move |text, mods| {
        let (Some(g), Some(w), Some(name)) = (g.upgrade(), weak.upgrade(), shell::extra(&text, &mods)) else { return false };
        w.run(&g, name, "");
        true
    });
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    let (g, weak) = (gui.weak(), Rc::downgrade(w));
    ui.window().on_winit_window_event(move |_, event| {
        if let Some(w) = weak.upgrade() { w.frame.activation_event(event); }
        if let (WindowEvent::Focused(on), Some(g), Some(w)) = (event, g.upgrade(), weak.upgrade()) {
            if *on { w.raised(&g); w.frame.focus_gained(); } else if let Some(ui) = w.ui.upgrade() { shell::release(&ui.global::<Shell>()); }
        }
        EventResult::Propagate
    });
}

/// Commands that work without a stored message.
fn for_file(name: &str) -> bool {
    matches!(name, "headers" | "source" | "print" | "export-pdf" | "save-messages" | "save-attachments"
        | "find-message" | "find-next" | "find-prev" | "close-window" | "front" | "main-window" | "minimize" | "paste-quote" | "quit" | "window")
        || name.starts_with("edit-") && name != "edit-new"
}

fn for_message(name: &str) -> bool {
    name.starts_with("tag-") || matches!(name, "reply" | "reply-all" | "reply-list" | "forward" | "browser" | "archive" | "delete" | "junk"
        | "source" | "headers" | "print" | "save-messages" | "forward-attached" | "edit-new" | "redirect" | "add-sender" | "toggle-read"
        | "toggle-flag" | "flag-color" | "set-priority" | "move" | "move-again" | "mute" | "block" | "copy" | "send-again" | "save-attachments"
        | "export-pdf" | "select-thread" | "open-window" | "open-conversation" | "task-from-message" | "apply-rules")
}

impl Window {
    fn raised(&self, g: &Gui) {
        if let Some(ui) = self.ui.upgrade() { menu(g, &ui); }
        if self.follow && self.row.id >= 0 { self.select(g); }
    }

    fn select(&self, g: &Gui) -> bool {
        let selected = || list::selected_row(g).is_some_and(|r| r.id == self.row.id);
        if !selected() { list::go_to(g, self.row.id); }
        selected()
    }

    /// Message commands act on this message. All others belong to the main window.
    fn run(&self, g: &Rc<Gui>, name: &str, target: &str) {
        if self.row.id < 0 && !for_file(name) { return; }
        if let Some(ui) = self.ui.upgrade() && shell::edit_in(g, &ui, name) { return; }
        match name {
            "find-message" => return self.pane.open_find(),
            "find-next" => return self.pane.find_again(true),
            "find-prev" => return self.pane.find_again(false),
            "links" => return if self.pane.ready() { self.pane.open_links() },
            "rule-from-message" => return g.rule_from_message(&self.row),
            _ if !for_message(name) => return g.run(name, target),
            _ => {}
        }
        let row = if self.row.id < 0 { self.row.clone() } else {
            match g.store.row(self.row.id) {
                Ok(Some(row)) if same(&row, &self.row) => row,
                Ok(_) => return self.frame.close(),
                Err(e) => return g.status(&format!("Could not read the message: {e}"), true),
            }
        };
        let output = |output| g.output_messages(&self.frame, vec![row.id], &row.subject, output);
        match name {
            "task-from-message" => g.capture_message(&row, self.pane.selected_text(), Some(self.frame.clone())),
            "reply" | "reply-all" | "reply-list" => g.compose_for(name, row, self.pane.selected_text()),
            "forward" | "forward-attached" | "edit-new" | "send-again" => g.compose_for(name, row, None),
            "flag-color" | "set-priority" => if let Some(mark) = marks::parse(name, target) && let Err(e) = g.apply_mark(vec![row], mark) {
                g.status(&format!("Could not update message: {e:#}"), true);
            },
            "toggle-flag" => {
                let on = row.flags & store::FLAGGED == 0;
                g.set_flags(vec![row], store::FLAGGED, on);
            }
            "headers" | "source" => show_source(g, &self.frame, row, name == "headers", |_| true),
            "save-attachments" => reader::save_all(g, &self.frame, row.id),
            "print" => output(Output::Print),
            "export-pdf" => output(Output::Pdf),
            "save-messages" => output(Output::Eml),
            "browser" => g.view_row_in_browser(&row),
            "archive" => g.act_rows(vec![row], Target::Archive),
            "delete" => g.act_rows(vec![row], Target::Trash),
            "junk" => g.act_rows(vec![row], Target::Junk),
            _ => if self.select(g) { g.run(name, target); }
        }
    }
}

fn title(gui: &Gui, row: &Row) -> String {
    let subject = if row.subject.trim().is_empty() { "(No subject)" } else { &row.subject };
    gui.account_of(row.folder_id).map_or_else(|| subject.to_owned(), |id| format!("{subject} — {}", gui.account_label(&id)))
}

/// Menu parts that follow the configuration, as in the main window.
fn menu(gui: &Gui, ui: &MessageWindow) {
    let main = gui.main_window();
    let (from, to) = (main.global::<Shell>(), ui.global::<Shell>());
    to.set_html(from.get_html());
    to.set_accounts(from.get_accounts());
    to.set_tags(from.get_tags());
    to.set_windows(from.get_windows());
}

/// Account names or the configuration changed.
pub fn retitle(gui: &Gui) {
    for w in windows(gui) {
        let Some(ui) = w.ui.upgrade() else { continue };
        ui.set_heading(title(gui, &w.row).into());
        menu(gui, &ui);
    }
}

/// Headless windows get no focus events.
#[cfg(test)]
pub fn raise(gui: &Gui) { windows(gui).last().unwrap().raised(gui); }

/// Load the windows again whose message id and conversation flag match.
pub fn refresh(gui: &Gui, wanted: impl Fn(i64, bool) -> bool) {
    for w in windows(gui).iter().filter(|w| wanted(w.row.id, w.pane.conversation)) { w.pane.render(Duration::ZERO); }
}

/// The whole list is known now, so conversations are complete.
pub fn list_ready(gui: &Gui) {
    for p in panes(gui).iter().filter(|p| p.conversation) { p.conversation_changed(gui); }
}

pub fn close_messages(gui: &Gui, ids: &[i64]) {
    for w in windows(gui).iter().filter(|w| ids.contains(&w.row.id)) { w.frame.close(); }
}

/// Show a message file without importing it.
pub fn open_eml(gui: &Gui, path: &Path) {
    let (g, path) = (gui.weak(), path.to_owned());
    runtime::spawn(async move {
        let file = path.clone();
        let raw = jobs::work("open-eml", move || std::fs::read(file)).await;
        let Some(g) = g.upgrade() else { return };
        match raw {
            Ok(Ok(raw)) => show_eml(&g, raw),
            _ => g.status(&format!("can't read {}", path.display()), true),
        }
    });
}

fn show_eml(gui: &Gui, raw: Vec<u8>) {
    let next = &gui.mail.message_windows.files;
    next.set(next.get() - 1);
    let msg = mail_parser::MessageParser::default().parse_headers(&raw);
    let msg = msg.as_ref();
    let row = Row {
        id: next.get(), folder_id: 0,
        date: msg.and_then(|m| m.date()).map_or(0, |d| d.to_timestamp()),
        sender: msg.and_then(|m| m.from()).and_then(|a| a.first()).and_then(|a| a.name().or(a.address())).unwrap_or_default().into(),
        subject: msg.and_then(|m| m.subject()).unwrap_or_default().into(),
        flags: store::SEEN, draft_schedule: None, sent_actions: 0, latest_sent_action: None, has_body: true,
        message_id: msg.and_then(|m| m.message_id()).map(str::to_owned),
        refs: String::new(), check: 0, vip: false, new_sender: false, attachment: false,
        flag_color: Default::default(), priority: Default::default(), keywords: String::new(),
        recipients: msg.and_then(|m| m.to()).and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or_default().into(),
        size: 0,
    };
    gui.files.borrow_mut().insert(row.id, Arc::new(raw));
    open_message(gui, row);
}

/// `id` comes from a notification. A rule can have moved the message since.
pub fn open_notification(gui: &Gui, id: i64) {
    gui.show_main();
    let Ok(Some(folder)) = gui.store.folder_of(id) else { return gui.status("This message is no longer available.", false) };
    if !folders::enter_folder(gui, folder) { return gui.status("This mailbox is no longer available.", false); }
    list::open_at(gui, id);
}
