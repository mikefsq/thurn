//! Terminal mail reader with folder navigation, a message list, and a preview pane.

use anyhow::Result;
use crate::terminal::{print, println};
use mail_parser::{MessageParser, MimeHeaders};
use ratatui::crossterm::event::{
    self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use thurn_core::Paths;
use thurn_core::config::Config;
use thurn_core::crypto::Tone;
use thurn_core::store::{self, Folder, Row, Store};
use thurn_core::sync::{Cmd, Engine, Event};

const FOLDER_PANE: u16 = 30;
const FROM_W: usize = 26;
const DATE_W: usize = 16;
const MAILBOX_W: usize = 14;
const SEARCH_LIMIT: usize = 5000;

pub fn fmt_date(ts: i64) -> String {
    jiff::Timestamp::from_second(ts).ok()
        .map(|d| d.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "?".into())
}

/// Truncate or pad by display columns so wide characters align.
fn fit(s: &str, w: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        let cw = c.width().unwrap_or(0);
        if used + cw > w.saturating_sub(1) && s.width() > w {
            out.push('…');
            used += 1;
            break;
        }
        out.push(c);
        used += cw;
    }
    out.extend(std::iter::repeat_n(' ', w.saturating_sub(used)));
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Folders,
    List,
    Preview,
}

/// Message list columns (keys 1-4, or click the header).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Col {
    From,
    Subject,
    Date,
    Mailbox,
}

impl Col {
    const ALL: [Col; 4] = [Col::From, Col::Subject, Col::Date, Col::Mailbox];

    fn name(self) -> &'static str {
        match self {
            Col::From => "From",
            Col::Subject => "Subject",
            Col::Date => "Date",
            Col::Mailbox => "Mailbox",
        }
    }
}

type Sort = Option<(Col, bool)>;

/// Pane bounds used for mouse input.
#[derive(Default)]
struct Hit {
    folders: Option<Rect>,
    folders_top: usize,
    list: Rect,
    /// Header cells: x range and column.
    cols: Vec<(u16, u16, Col)>,
    preview: Rect,
    /// Pop-up (move / attachments / help / accounts) and the row of its first item.
    popup: Option<(Rect, u16)>,
    /// First item shown in a scrolled pop-up list (links).
    popup_top: usize,
    /// Last left click (time, column, row), for double clicks.
    last_click: Option<(Instant, u16, u16)>,
    dragging: Option<Pane>,
    bars: Vec<Bar>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pane {
    Folders,
    List,
    Preview,
}

/// A scroll bar in a pane's right border: `track` is one column wide.
#[derive(Clone, Copy, Debug)]
struct Bar {
    pane: Pane,
    track: Rect,
    total: usize,
    view: usize,
    offset: usize,
}

impl Bar {
    /// Thumb start row (relative to the track) and length.
    fn thumb(&self) -> (u16, u16) {
        let h = self.track.height as usize;
        if h == 0 { return (0, 0); }
        let len = (h * self.view / self.total.max(1)).clamp(1, h);
        let room = self.total.saturating_sub(self.view).max(1);
        let start = (h - len) * self.offset.min(room) / room;
        (start as u16, len as u16)
    }

    /// The offset that puts the thumb's top at row `y` (dragging).
    fn offset_at(&self, y: u16) -> usize {
        if self.track.height == 0 { return self.offset; }
        let (_, len) = self.thumb();
        let span = (self.track.height - len).max(1) as usize;
        let rel = (y.saturating_sub(self.track.y) as usize).min(span);
        rel * self.total.saturating_sub(self.view) / span
    }

    fn draw(&self, f: &mut Frame) {
        if self.total <= self.view || self.track.height == 0 {
            return;
        }
        let (start, len) = self.thumb();
        let buf = f.buffer_mut();
        for i in 0..self.track.height {
            let on = i >= start && i < start + len;
            if let Some(cell) = buf.cell_mut((self.track.x, self.track.y + i)) {
                cell.set_symbol(if on { "█" } else { "│" });
                cell.set_style(Style::new().fg(if on { Color::Gray } else { Color::DarkGray }));
            }
        }
    }
}

/// Rows a paragraph takes when wrapped to `width` (for the preview's bar).
fn wrapped_rows(lines: &[Line], width: u16) -> usize {
    Paragraph::new(lines.to_vec()).wrap(Wrap { trim: false }).line_count(width.max(1))
}

fn max_scroll(rows: usize, height: u16) -> u16 {
    rows.saturating_sub(height as usize).min(u16::MAX as usize) as u16
}

// Only the thread that entered the TUI owns the terminal. A worker panic or
// a panic while suspended in the editor must not switch the user's screen.
thread_local! { static TERM_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

fn term_init() -> Result<ratatui::DefaultTerminal> {
    use ratatui::crossterm::{execute, terminal};
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| { term_restore(); previous(info); }));
    });
    terminal::enable_raw_mode()?;
    TERM_ACTIVE.set(true);
    let mut out = std::io::stdout();
    let result = execute!(out, terminal::EnterAlternateScreen, event::EnableMouseCapture)
        .and_then(|()| ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(out)));
    Ok(result.inspect_err(|_| term_restore())?)
}

fn term_restore() {
    if TERM_ACTIVE.replace(false) {
        let _ = ratatui::crossterm::execute!(std::io::stdout(), event::DisableMouseCapture, ratatui::crossterm::cursor::Show);
        let _ = ratatui::try_restore();
    }
}

/// One line of the message list (threads may fold into one line).
#[derive(Clone)]
struct ListLine {
    row: usize,
    depth: u16,
    count: usize,
    collapsed: bool,
    thread_unread: bool,
    /// First message of the thread: the key for folding.
    root: i64,
    /// Use the row that established the thread's position as its summary.
    lead: Option<usize>,
}

enum Overlay {
    Move { account: String, folders: Vec<String>, filter: String, sel: usize },
    Attach { id: i64, items: Vec<thurn_core::attachments::Attachment>, sel: usize },
    Links { items: Vec<thurn_render::Link>, sel: usize },
    Help,
    /// Permanent deletion requires confirmation when the message is already in Trash.
    ConfirmAttachment { raw: Vec<u8>, index: usize, name: String, open: bool },
    ConfirmDelete { row: Row, forever: bool },
}

fn attachment_position(
    previous: &[thurn_core::attachments::Attachment],
    selected: usize,
    updated: &[thurn_core::attachments::Attachment],
) -> Option<usize> {
    let item = previous.get(selected)?;
    let same = |a: &thurn_core::attachments::Attachment, b: &thurn_core::attachments::Attachment| {
        a.name == b.name && a.content_type.eq_ignore_ascii_case(&b.content_type)
    };
    if previous.len() == updated.len() && previous.iter().zip(updated).all(|(a, b)| {
        same(a, b) && a.index == b.index && a.on_server == b.on_server && a.size == b.size
    }) {
        return Some(selected);
    }
    let mut matches = updated.iter().enumerate().filter(|(_, a)| same(a, item));
    let (first, _) = matches.next()?;
    if matches.next().is_none() && previous.iter().filter(|a| same(a, item)).count() == 1 {
        return Some(first);
    }
    if previous.iter().filter(|a| same(a, item) && a.size == item.size).count() != 1 {
        return None;
    }
    let mut by_size = updated.iter().enumerate().filter(|(_, a)| same(a, item) && a.size == item.size);
    let (pos, _) = by_size.next()?;
    by_size.next().is_none().then_some(pos)
}

#[cfg(test)]
mod attachment_selection_tests {
    use super::*;
    use thurn_core::attachments::Attachment;

    fn item(index: usize, name: &str, size: usize) -> Attachment {
        Attachment { index, name: name.into(), content_type: "text/plain".into(), size, on_server: false }
    }

    #[test]
    fn follows_the_file_across_a_refresh() {
        let old = [item(0, "first.txt", 4), item(1, "notes.txt", 12)];
        let new = [item(0, "notes.txt", 12), item(1, "first.txt", 4)];
        assert_eq!(attachment_position(&old, 1, &new), Some(0));
        assert_eq!(attachment_position(&old, 1, &new[1..]), None);
    }

    #[test]
    fn duplicate_names_need_a_unique_size_after_a_change() {
        let old = [item(0, "notes.txt", 4), item(1, "notes.txt", 12)];
        assert_eq!(attachment_position(&old, 1, &old[..1]), None);
        assert_eq!(attachment_position(&old, 1, &old[1..]), Some(0));
        let identical = [item(0, "notes.txt", 4), item(1, "notes.txt", 4)];
        assert_eq!(attachment_position(&identical, 0, &identical[1..]), None);
    }
}

enum AccountAction {
    EditConfig,
    Test(String),
    Add,
    Remove(String),
}

#[derive(Clone, Copy, PartialEq)]
enum ReplyMode {
    Reply,
    All,
    Forward,
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    AllInboxes,
    Folder(i64),
}

use thurn_core::folder_tree::Node;

#[derive(Clone, Copy)]
enum ReadTimer {
    WaitingForBody,
    Shown(Instant),
    Suppressed,
}

struct Preview {
    id: i64,
    /// Encrypted and needs the passphrase (D asks for it).
    locked: bool,
    /// Signed by OpenPGP keys we don't have (K looks them up).
    unknown_keys: Vec<String>,
    /// Rows the text takes on screen, wrapped (set when drawn).
    rows: usize,
    rows_width: u16,
    links: Vec<thurn_render::Link>,
    /// Rewrap when the pane width differs from the previous layout.
    width: u16,
    /// Decrypted for display: never written out (no browser view).
    decrypted: bool,
    /// Text or HTML version, as chosen for this message (buttons / H).
    choice: thurn_render::Choice,
    html: bool,
    /// Retain the rendered row for hit testing the body selector.
    switch_line: Option<usize>,
    switch_row: Option<usize>,
    lines: Vec<Line<'static>>,
    scroll: u16,
    read_timer: ReadTimer,
}

/// A send or save still running after Esc.
struct Detached {
    rx: std::sync::mpsc::Receiver<Result<String, String>>,
    /// Its composition ([`thurn_core::compose::Draft::compose_id`]): not
    /// submitted again until this finishes.
    compose_id: String,
    /// Keep the hidden send editor until the engine confirms submission. Saves can finish while
    /// the editor stays visible.
    editor: Option<crate::compose_tui::ComposeView>,
}

struct App {
    cfg: Config,
    store: Store,
    engine: Engine,
    folders: Vec<Folder>,
    tree: Vec<Node>,
    collapsed: HashSet<Vec<String>>,
    tree_sel: usize,
    view: View,
    rows: Vec<Row>,
    sel: usize,
    top: usize,
    preview: Option<Preview>,
    focus: Focus,
    show_folders: bool,
    input: Option<String>,
    /// Active composer temporarily replaces the reader panes.
    composer: Option<crate::compose_tui::ComposeView>,
    compose_result: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// What `compose_result` waits for (Esc stops waiting).
    compose_action: Option<thurn_core::send::ComposeAction>,
    /// The composition `compose_result` waits for.
    compose_id: String,
    /// Report detached operation results in the status line even after the user stops waiting.
    detached: Vec<Detached>,
    /// Reopen failed detached sends when the active editor becomes available.
    reopen: Vec<(crate::compose_tui::ComposeView, String)>,
    /// `q` was pressed once while `detached` was pending.
    quit_armed: bool,
    /// Suspend the TUI before handing the terminal to the external editor.
    external_edit: bool,
    calendar: Option<crate::calendar_tui::CalendarView>,
    people: Option<crate::contacts_tui::ContactsView>,
    /// Calendar / Contacts actions still running after their screen closed;
    /// their results go to the status line.
    background: Vec<crate::calendar_tui::Jobs>,
    contacts: thurn_core::contacts::Book,
    /// Set by the background checker when it stored new results.
    checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Text width of the preview pane (set when drawn).
    preview_w: u16,
    /// A message to send once gpg-agent has the passphrase (screen suspended).
    send_after_unlock: Option<thurn_core::compose::Draft>,
    /// A message to decrypt with the screen suspended (gpg-agent may ask
    /// for the passphrase on this terminal).
    unlock: Option<i64>,
    /// Signer keys to look up with the screen suspended (asks first).
    fetch_keys: Option<Vec<String>>,
    paths: Paths,
    rx: mpsc::Receiver<Event>,
    /// Accounts screen: Some(selected index) while open.
    accounts: Option<usize>,
    account_action: Option<AccountAction>,
    /// The missing-attachment warning was shown for this Send.
    attach_warned: bool,
    lines: Vec<ListLine>,
    threaded: bool,
    folded: HashSet<i64>,
    sort: Sort,
    hit: Hit,
    overlay: Option<Overlay>,
    query: Option<String>,
    status: String,
    error: bool,
    list_h: usize,
    preview_h: u16,
}

fn new_app(cfg: Config, paths: Paths) -> Result<App> {
    let (tx, rx) = mpsc::channel();
    let store = Store::open(&paths)?;
    let engine = Engine::start_with_store(&cfg, &paths, tx, false, &store)?;
    let setup = cfg.accounts.is_empty() && cfg.dav.is_empty() && cfg.local.is_empty();
    let notice = thurn_core::filters::Filters::detect(&cfg, &paths).startup_notice(&cfg);
    Ok(App {
        store,
        cfg,
        engine,
        folders: vec![],
        tree: vec![],
        collapsed: HashSet::new(),
        tree_sel: 0,
        view: View::AllInboxes,
        rows: vec![],
        sel: 0,
        top: 0,
        preview: None,
        focus: Focus::List,
        show_folders: true,
        input: None,
        composer: None,
        compose_result: None,
        detached: vec![],
        reopen: vec![],
        quit_armed: false,
        compose_action: None,
        compose_id: String::new(),
        external_edit: false,
        calendar: None,
        people: None,
        background: vec![],
        send_after_unlock: None,
        preview_w: 80,
        contacts: Default::default(),
        checks_dirty: Default::default(),
        unlock: None,
        fetch_keys: None,
        paths,
        rx,
        accounts: setup.then_some(0),
        account_action: None,
        attach_warned: false,
        lines: vec![],
        threaded: true,
        folded: HashSet::new(),
        sort: Some((Col::Date, false)),
        hit: Hit::default(),
        overlay: None,
        query: None,
        error: notice.is_some(),
        status: notice.unwrap_or_else(|| "starting sync…".into()),
        list_h: 20,
        preview_h: 20,
    })
}

pub fn run(cfg: Config, paths: Paths) -> Result<()> {
    let mut app = new_app(cfg, paths)?;
    #[cfg(unix)]
    thurn_core::store::privacy::upgrade_in_background(&app.paths);
    app.soft(App::reload_folders);
    app.load_ui_state();
    app.contacts.reload(&app.paths);
    let dirty = app.checks_dirty.clone();
    let checks = thurn_core::checks::start_background(app.contacts.clone(), &app.paths, move || dirty.store(true, std::sync::atomic::Ordering::Relaxed));
    app.soft(|a| { a.reload_rows()?; a.select(0) });

    let mut term = term_init()?;
    let res = app.event_loop(&mut term, &checks);
    term_restore();
    res
}

impl App {
    fn soft<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Option<T> {
        work(self).map_err(|e| {
            log::warn!("tui: {e:#}");
            (self.status, self.error) = (format!("{e:#}"), true);
        }).ok()
    }

    fn event_loop(&mut self, term: &mut ratatui::DefaultTerminal, checks: &thurn_core::checks::Background) -> Result<()> {
        let mut last_reload = Instant::now();
        let (mut dirty_folders, mut dirty_rows) = (false, false);
        loop {
            term.draw(|f| self.draw(f))?;
            // Rewrap the preview after the pane width changes.
            if self.preview.as_ref().is_some_and(|p| p.width != self.preview_w.max(20)) && self.composer.is_none() {
                self.soft(|a| a.show_preview(true));
                continue;
            }
            if event::poll(Duration::from_millis(150))? {
                match event::read()? {
                    TermEvent::Key(k) if k.kind == KeyEventKind::Press && self.soft(|a| a.on_key(k)) == Some(false) => return Ok(()),
                    TermEvent::Mouse(m) => { self.soft(|a| a.on_mouse(m)); }
                    _ => {}
                }
            }
            if let Some(c) = &mut self.calendar {
                c.tick();
            }
            for j in &mut self.background {
                if let Some((text, error)) = j.poll() {
                    (self.status, self.error) = (text, error);
                }
            }
            self.background.retain(|j| j.busy());
            if let Some(p) = &mut self.people {
                p.tick();
                if let Some(e) = p.take_editor() {
                    term_restore();
                    let result = crate::compose_ui::edit_contact(&self.paths, &e.card);
                    *term = term_init()?;
                    p.edited(e, result);
                }
            }
            if std::mem::take(&mut self.external_edit)
                && let Some(c) = &mut self.composer
            {
                term_restore();
                let result = (|| -> Result<thurn_core::compose::Draft> {
                    let mut d = c.draft();
                    let edited = crate::compose_ui::edit_text(&self.paths, "txt", &d.to_text())?;
                    d.apply_text(&self.cfg, &edited)?;
                    Ok(d)
                })();
                *term = term_init()?;
                match result {
                    Ok(d) => c.reload(d),
                    Err(e) => c.say(format!("{e:#}"), true),
                }
            }
            if let Some(d) = self.send_after_unlock.take() {
                term_restore();
                println!("Signing — GnuPG may ask for your passphrase…");
                let unlocked = thurn_core::crypto::unlock(&d.security, &d.from.email);
                *term = term_init()?;
                match unlocked {
                    Ok(()) => self.send_now(d),
                    Err(e) => {
                        if let Some(c) = &mut self.composer {
                            c.say(format!("{e:#}"), true);
                        }
                    }
                }
            }
            if let Some(id) = self.unlock.take() {
                term_restore();
                println!("Decrypting — GnuPG may ask for your passphrase…");
                if let Ok(Some(raw)) = self.store.load_body(id) {
                    let _ = thurn_core::crypto::open(&raw);  // GnuPG's agent caches the passphrase between operations.
                }
                *term = term_init()?;
                self.status.clear();
                self.soft(|a| a.show_preview(true));
            }
            if let Some(keys) = self.fetch_keys.take() {
                term_restore();
                let ks = self.cfg.keyserver().to_string();
                println!();
                println!("Look up the signer's key {} on {ks}?", keys.join(", "));
                println!("The keyserver learns that someone looked up this key.");
                print!("[y/N] ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if answer.trim().eq_ignore_ascii_case("y") {
                    for (who, res) in thurn_core::crypto::fetch_keys(&keys, &ks) {
                        match res {
                            Ok(f) => println!("{who}: imported {}", f.join(", ")),
                            Err(e) => println!("{who}: {e:#}"),
                        }
                    }
                    print!("Press Enter to return to thurn ");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    let _ = std::io::stdin().read_line(&mut String::new());
                }
                *term = term_init()?;
                self.soft(|a| a.show_preview(true));
            }
            if let Some(action) = self.account_action.take() {
                term_restore();
                // Removal needs exclusive use of the profile. Resume sync on
                // cancellation and errors as well as after successful removal.
                let stopped = matches!(action, AccountAction::Remove(_));
                if stopped { self.engine.stop(); }
                let changed = self.run_account_action(action);
                println!();
                print!("Press Enter to return to thurn ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let _ = std::io::stdin().read_line(&mut String::new());
                *term = term_init()?;
                if (changed || stopped)
                    && let Err(e) = self.restart() {
                        (self.status, self.error) = (format!("{e:#}"), true);
                    }
            }
            let mut i = 0;
            while i < self.detached.len() {
                let result = match self.detached[i].rx.try_recv() {
                    Ok(r) => r,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("The mail engine stopped before confirming the send or save; check Drafts and Sent.".into()),
                    Err(_) => {
                        i += 1;
                        continue;
                    }
                };
                let done = self.detached.remove(i);
                self.quit_armed = false;
                match (result, done.editor) {
                    (Ok(message), _) => (self.status, self.error) = (message, false),
                    // Not confirmed: the editor comes back with the text.
                    (Err(error), Some(editor)) => {
                        (self.status, self.error) = (format!("{error} (the message is back in its editor)"), true);
                        self.reopen.push((editor, error));
                    }
                    (Err(error), None) => (self.status, self.error) = (error, true),
                }
            }
            if self.composer.is_none()
                && self.compose_result.is_none()
                && let Some((mut editor, error)) = self.reopen.pop()
            {
                editor.say(error, true);
                self.composer = Some(editor);
            }
            if let Some(rx) = &self.compose_result {
                let result = match rx.try_recv() {
                    Ok(r) => Some(r),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("The mail engine stopped before confirming the operation.".into())),
                    Err(_) => None,
                };
                if let Some(result) = result {
                    self.compose_result = None;
                    self.compose_action = None;
                    match result {
                        Ok(message) => {
                            self.composer = None;
                            self.status = message;
                        }
                        Err(error) => {
                            if let Some(c) = &mut self.composer { c.say(error, true); }
                        }
                    }
                }
            }
            let events: Vec<Event> = self.rx.try_iter().collect();
            if events.iter().any(|e| matches!(e, Event::Changed(_) | Event::Body(_) | Event::Folders)) {
                checks.notify();
            }
            for ev in events {
                match ev {
                    Event::Status(s) => (self.status, self.error) = (s, false),
                    Event::Error(s) => (self.status, self.error) = (s, true),
                    Event::Folders => dirty_folders = true,
                    Event::Changed(fid) => {
                        dirty_folders = true;
                        dirty_rows |= self.query.is_none() && self.view_folders(self.view).contains(&fid);
                    }
                    Event::Body(id) => { self.soft(|a| a.body_ready(id)); }
                    Event::Found(ids) => { self.soft(|a| a.merge_found(ids)); }
                    Event::Done(_) => {}
                }
            }
            // Throttle list redraws to twice a second during sync and check-result refreshes to
            // once every five seconds.
            if last_reload.elapsed() > Duration::from_secs(5) && self.checks_dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                dirty_rows = true;
            }
            if (dirty_folders || dirty_rows) && last_reload.elapsed() > Duration::from_millis(500) {
                if dirty_folders { self.soft(Self::reload_folders); }
                if dirty_rows { self.soft(Self::reload_rows); }
                (dirty_folders, dirty_rows) = (false, false);
                last_reload = Instant::now();
            }
            self.maybe_mark_read();
        }
    }

    fn body_ready(&mut self, id: i64) -> Result<()> {
        if self.cur().is_some_and(|r| r.id == id) {
            self.show_preview(true)?;
        }
        if let Some(Overlay::Attach { id: oid, items, sel }) = &mut self.overlay
            && *oid == id
            && let Some(raw) = self.store.load_body(id)?
        {
            let updated = thurn_core::attachments::list(&raw);
            if let Some(pos) = attachment_position(items, *sel, &updated) {
                *items = updated;
                *sel = pos;
                self.status = "Attachments downloaded.".into();
            } else {
                self.overlay = None;
                self.status = "Attachment list changed. Reopen it to select a file.".into();
            }
        }
        Ok(())
    }

    fn merge_found(&mut self, mut ids: Vec<i64>) -> Result<()> {
        let Some(q) = &self.query else { return Ok(()) };
        let mut known: HashSet<_> = self.rows.iter().map(|r| r.id).collect();
        ids.retain(|id| known.insert(*id));
        if !ids.is_empty() {
            let keep = self.cur().map(|r| r.id);
            self.rows.extend(self.store.search_in(&self.cfg.resolve_search(q), Some(&self.search_folders()), Some(&ids), SEARCH_LIMIT)?);
            self.apply_sort();
            self.rebuild_lines(keep);
        }
        Ok(())
    }

    fn search_folders(&self) -> Vec<i64> {
        self.folders.iter().map(|f| f.id).collect()
    }

    fn view_folders(&self, view: View) -> Vec<i64> {
        match view {
            View::AllInboxes => {
                self.folders.iter().filter(|f| f.special.as_deref() == Some("inbox")).map(|f| f.id).collect()
            }
            View::Folder(id) => vec![id],
        }
    }

    fn reload_folders(&mut self) -> Result<()> {
        self.folders = self.store.configured_folders(&self.cfg)?;
        self.build_tree();
        Ok(())
    }

    fn build_tree(&mut self) {
        let mut tree = thurn_core::folder_tree::build(&self.cfg, &self.folders);
        tree.retain(|n| !(1..n.key.len()).any(|l| self.collapsed.contains(&n.key[..l])));
        self.tree = tree;
        self.tree_sel = self.tree_sel.min(self.tree.len().saturating_sub(1));
    }

    fn reload_rows(&mut self) -> Result<()> {
        self.load_view(self.view, self.query.clone(), false)
    }

    fn load_view(&mut self, view: View, query: Option<String>, reset: bool) -> Result<()> {
        // Commit the view and its rows together, so a failed lookup leaves the old list usable.
        let rows = match &query {
            Some(q) => self.store.search(&self.cfg.resolve_search(q), Some(&self.search_folders()), SEARCH_LIMIT)?,
            None => self.store.list(&self.view_folders(view))?,
        };
        (self.view, self.query) = (view, query);
        let keep = if reset {
            (self.sel, self.top) = (0, 0);
            None
        } else {
            self.cur().map(|r| r.id)
        };
        self.rows = rows;
        self.apply_sort();
        self.rebuild_lines(keep);
        Ok(())
    }


    fn ui_state_path(&self) -> std::path::PathBuf {
        self.paths.data_dir.join("tui-state")
    }

    /// Persist sorting, threading, folder visibility, expansion and selection between sessions.
    fn load_ui_state(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.ui_state_path()) else { return };
        for line in text.lines() {
            let Some((k, v)) = line.split_once(" = ") else { continue };
            match k {
                "sort" => {
                    let mut w = v.split_whitespace();
                    self.sort = match (w.next(), w.next()) {
                        (Some(c), Some(d)) => {
                            Col::ALL.into_iter().find(|x| x.name().eq_ignore_ascii_case(c)).map(|c| (c, d == "asc"))
                        }
                        _ => None,
                    };
                }
                "threads" => self.threaded = v == "on",
                "folders" => self.show_folders = v == "on",
                "collapsed" => {
                    self.collapsed.insert(v.split('\u{1f}').map(str::to_string).collect());
                }
                "view" => {
                    if let Some((acct, name)) = v.split_once('\u{1f}')
                        && let Some(f) = self.folders.iter().find(|f| f.account == acct && f.name == name)
                    {
                        self.view = View::Folder(f.id);
                    }
                }
                _ => {}
            }
        }
        if !self.show_folders && self.focus == Focus::Folders {
            self.focus = Focus::List;
        }
        self.build_tree();
        if let View::Folder(id) = self.view
            && let Some(i) = self.tree.iter().position(|n| n.folder == Some(id))
        {
            self.tree_sel = i;
        }
    }

    fn save_ui_state(&self) {
        let onoff = |b: bool| if b { "on" } else { "off" };
        let mut t = String::new();
        t.push_str(&match self.sort {
            Some((c, asc)) => format!("sort = {} {}\n", c.name().to_lowercase(), if asc { "asc" } else { "desc" }),
            None => "sort = none\n".into(),
        });
        t.push_str(&format!("threads = {}\nfolders = {}\n", onoff(self.threaded), onoff(self.show_folders)));
        let mut collapsed: Vec<String> = self.collapsed.iter().map(|k| k.join("\u{1f}")).collect();
        collapsed.sort();
        for c in collapsed {
            t.push_str(&format!("collapsed = {c}\n"));
        }
        if let View::Folder(id) = self.view
            && let Some(f) = self.folders.iter().find(|f| f.id == id)
        {
            t.push_str(&format!("view = {}\u{1f}{}\n", f.account, f.name));
        }
        let path = self.ui_state_path();
        if thurn_core::save_ui_state(&path, &t).is_err() {
            log::warn!("cannot save {}", path.display());
        }
    }

    fn show_mailbox(&self) -> bool {
        self.query.is_some() || self.view == View::AllInboxes
    }

    /// Sort `rows`; threads then follow the order of their first message.
    fn apply_sort(&mut self) {
        let Some((col, asc)) = self.sort else {
            self.rows.sort_by_key(|r| std::cmp::Reverse(r.id));
            return;
        };
        let labels: HashMap<i64, String> =
            self.folders.iter().map(|f| (f.id, self.folder_label(f.id).to_lowercase())).collect();
        let key = |r: &Row| -> String {
            match col {
                Col::From => r.sender.to_lowercase(),
                Col::Subject => thurn_core::threads::base_subject(&r.subject),
                Col::Mailbox => labels.get(&r.folder_id).cloned().unwrap_or_default(),
                Col::Date => String::new(),
            }
        };
        use std::cmp::Reverse;
        match (col, asc) {
            (Col::Date, true) => self.rows.sort_by_key(|r| (r.date, r.id)),
            (Col::Date, false) => self.rows.sort_by_key(|r| Reverse((r.date, r.id))),
            // Prefer newer mail on sort ties in either direction.
            (_, true) => self.rows.sort_by_cached_key(|r| (key(r), Reverse(r.date))),
            (_, false) => self.rows.sort_by_cached_key(|r| (Reverse(key(r)), Reverse(r.date))),
        }
    }

    /// Key 1-4 / header click: ascending → descending → no sort.
    fn cycle_sort(&mut self, col: Col) -> Result<()> {
        if col == Col::Mailbox && !self.show_mailbox() {
            self.status = "no Mailbox column in a single folder".into();
            return Ok(());
        }
        self.sort = match self.sort {
            Some((c, true)) if c == col => Some((col, false)),
            Some((c, false)) if c == col => None,
            _ => Some((col, true)),
        };
        self.status = match self.sort {
            Some((c, asc)) => format!("sorted by {} {}", c.name(), if asc { "▲ ascending" } else { "▼ descending" }),
            None => "not sorted (as stored, newest first)".into(),
        };
        self.save_ui_state();
        // Show the first result after the user chooses a new sort order.
        self.apply_sort();
        self.rebuild_lines(None);
        (self.sel, self.top) = (0, 0);
        self.show_preview(false)
    }

    fn on_mouse(&mut self, m: MouseEvent) -> Result<()> {
        if self.compose_result.is_some() { return Ok(()); }
        if let Some(c) = &mut self.composer {
            let o = c.mouse(&self.cfg, m);
            self.compose_outcome(o);
            return Ok(());
        }
        // Ignore mouse events in Calendar and Contacts so they cannot reach the underlying mail
        // list.
        if self.calendar.is_some() || self.people.is_some() {
            return Ok(());
        }
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut double = false;
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let now = Instant::now();
            double = self.hit.last_click.is_some_and(|(t, c, r)| {
                now.duration_since(t) < Duration::from_millis(400) && c.abs_diff(m.column) <= 1 && r == m.row
            });
            self.hit.last_click = if double { None } else { Some((now, m.column, m.row)) };
        }
        if self.overlay.is_some() || self.accounts.is_some() {
            return self.popup_mouse(m, double);
        }
        if self.input.is_some() {
            return Ok(());
        }
        let inside = |r: Rect| m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
        let on_bar = self.hit.bars.iter().copied().find(|b| {
            m.column == b.track.x && m.row >= b.track.y && m.row < b.track.y + b.track.height && b.total > b.view
        });
        if let Some(bar) = on_bar {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let (start, len) = bar.thumb();
                    let y = m.row - bar.track.y;
                    if y < start {
                        self.page(bar.pane, false)?;
                    } else if y >= start + len {
                        self.page(bar.pane, true)?;
                    } else {
                        self.hit.dragging = Some(bar.pane);
                    }
                    return Ok(());
                }
                MouseEventKind::Drag(MouseButton::Left) => {}
                _ => {}
            }
        }
        if let MouseEventKind::Drag(MouseButton::Left) = m.kind {
            if let Some(pane) = self.hit.dragging
                && let Some(bar) = self.hit.bars.iter().copied().find(|b| b.pane == pane)
            {
                self.scroll_to(pane, bar.offset_at(m.row))?;
            }
            return Ok(());
        }
        if let MouseEventKind::Up(_) = m.kind {
            self.hit.dragging = None;
        }
        let in_folders = self.hit.folders.is_some_and(inside);
        let (list, preview) = (self.hit.list, self.hit.preview);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if in_folders {
                    let r = self.hit.folders.unwrap();
                    let i = self.hit.folders_top + (m.row - r.y) as usize;
                    let Some(node) = self.tree.get(i) else { return Ok(()) };
                    self.tree_sel = i;
                    self.focus = Focus::Folders;
                    let arrow_x = r.x + 2 * node.depth as u16;
                    if node.has_children && (m.column == arrow_x || m.column == arrow_x + 1) {
                        self.toggle_node();
                    } else if node.key.is_empty() || node.folder.is_some() {
                        let k = if double { enter } else { KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE) };
                        self.folder_key(k)?;
                    } else {
                        self.toggle_node();
                    }
                } else if inside(list) {
                    self.focus = Focus::List;
                    if m.row == list.y {
                        if let Some(&(_, _, col)) = self.hit.cols.iter().find(|(a, b, _)| m.column >= *a && m.column < *b) {
                            self.cycle_sort(col)?;
                        }
                    } else {
                        let i = self.top + (m.row - list.y - 1) as usize;
                        if i < self.lines.len() {
                            self.select(i)?;
                            if double {
                                self.list_key(enter)?;
                            }
                        }
                    }
                } else if inside(preview) {
                    self.focus = Focus::Preview;
                    let (ix, iy) = (preview.x + 1, preview.y + 1);
                    if let Some(p) = &self.preview
                        && let Some(row) = p.switch_row
                        && m.row >= iy
                        && (m.row - iy) as usize + p.scroll as usize == row
                    {
                        let col = m.column.saturating_sub(ix) as usize;
                        let text_end = SWITCH_TEXT.len();
                        let html_start = text_end + SWITCH_GAP.len();
                        if col < text_end {
                            self.choose_version(false)?;
                        } else if col >= html_start && col < html_start + SWITCH_HTML.len() {
                            self.choose_version(true)?;
                        }
                    }
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = m.kind == MouseEventKind::ScrollDown;
                if in_folders {
                    let n = self.tree.len();
                    self.tree_sel = if down { (self.tree_sel + 1).min(n.saturating_sub(1)) } else { self.tree_sel.saturating_sub(1) };
                } else if inside(list) {
                    self.select(if down { self.sel + 3 } else { self.sel.saturating_sub(3) })?;
                } else if inside(preview) {
                    self.scroll_preview(if down { 3 } else { -3 });
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A page down / up in a pane (scroll bar clicks).
    fn page(&mut self, pane: Pane, down: bool) -> Result<()> {
        match pane {
            Pane::List => {
                // Keep the selection at the same screen position during a page scroll.
                let page = self.list_h.max(1);
                let last_top = self.lines.len().saturating_sub(page);
                let top = if down { (self.top + page).min(last_top) } else { self.top.saturating_sub(page) };
                let row = self.sel.saturating_sub(self.top);
                self.top = top;
                self.select((top + row).min(self.lines.len().saturating_sub(1)))?;
            }
            Pane::Preview => {
                let page = self.preview_h.saturating_sub(1).max(1) as i32;
                self.scroll_preview(if down { page } else { -page });
            }
            Pane::Folders => {
                let page = self.hit.folders.map_or(10, |r| r.height as usize).max(1);
                let n = self.tree.len();
                self.tree_sel = if down { (self.tree_sel + page).min(n.saturating_sub(1)) } else { self.tree_sel.saturating_sub(page) };
            }
        }
        Ok(())
    }

    /// Scroll a pane so its first visible row is `offset` (dragging a thumb).
    fn scroll_to(&mut self, pane: Pane, offset: usize) -> Result<()> {
        match pane {
            Pane::List => {
                self.top = offset;
                let sel = self.sel.clamp(offset, offset + self.list_h.saturating_sub(1));
                if sel != self.sel {
                    self.select(sel)?;
                }
            }
            Pane::Preview => {
                if let Some(p) = &mut self.preview {
                    p.scroll = offset.min(u16::MAX as usize) as u16;
                }
            }
            Pane::Folders => {
                let h = self.hit.folders.map_or(10, |r| r.height as usize);
                self.tree_sel = (offset + h.saturating_sub(1)).min(self.tree.len().saturating_sub(1));
            }
        }
        Ok(())
    }

    /// A double click activates the selected item. Clicking outside the popup dismisses it.
    fn popup_mouse(&mut self, m: MouseEvent, double: bool) -> Result<()> {
        let Some((r, first)) = self.hit.popup else { return Ok(()) };
        let inside = m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let item = (m.row >= first).then(|| (m.row - first) as usize);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if !inside || matches!(self.overlay, Some(Overlay::Help)) => {
                self.overlay = None;
                self.accounts = None;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.accounts.is_some() {
                    if let Some(i) = item.filter(|i| *i < usize::from(r.height.saturating_sub(3)) / 2 * 2).map(|i| self.hit.popup_top + i / 2).filter(|&i| i < self.account_count()) {
                        self.accounts = Some(i);
                    }
                    return Ok(());
                }
                let Some(i) = item else { return Ok(()) };
                let ok = match &mut self.overlay {
                    Some(Overlay::Move { folders, filter, sel, .. }) => {
                        let f = filter.to_lowercase();
                        let n = folders.iter().filter(|x| x.to_lowercase().contains(&f)).take(30).count();
                        (i < n).then(|| *sel = i).is_some()
                    }
                    Some(Overlay::Attach { items, sel, .. }) => (i < items.len()).then(|| *sel = i).is_some(),
                    Some(Overlay::Links { items, sel }) => {
                        let i = i + self.hit.popup_top;
                        (i < items.len()).then(|| *sel = i).is_some()
                    }
                    _ => false,
                };
                if ok && double
                    && let Some(ov) = self.overlay.take()
                {
                    self.overlay = self.overlay_key(ov, key(KeyCode::Enter))?;
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if inside && !matches!(self.overlay, Some(Overlay::Help)) => {
                let code = if m.kind == MouseEventKind::ScrollDown { KeyCode::Down } else { KeyCode::Up };
                if self.accounts.is_some() {
                    let n = self.account_count();
                    self.accounts = self.accounts.map(|s| if code == KeyCode::Down { (s + 1).min(n.saturating_sub(1)) } else { s.saturating_sub(1) });
                } else if let Some(ov) = self.overlay.take() {
                    self.overlay = self.overlay_key(ov, key(code))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn cur(&self) -> Option<&Row> {
        self.lines.get(self.sel).and_then(|l| self.rows.get(l.row))
    }

    fn cur_mut(&mut self) -> Option<&mut Row> {
        let i = self.lines.get(self.sel)?.row;
        self.rows.get_mut(i)
    }

    /// Use flat rows for search results. In threaded folders, collapsed conversations occupy one
    /// row.
    fn rebuild_lines(&mut self, keep: Option<i64>) {
        let flat = |row: usize, id: i64| ListLine { row, depth: 0, count: 1, collapsed: false, thread_unread: false, root: id, lead: None };
        if !self.threaded || self.query.is_some() {
            self.lines = self.rows.iter().enumerate().map(|(i, r)| flat(i, r.id)).collect();
        } else {
            let built = thurn_core::threads::build(&self.rows);
            let mut out = Vec::with_capacity(built.len());
            let mut i = 0;
            while i < built.len() {
                let start = i;
                while i < built.len() && built[i].thread == built[start].thread {
                    i += 1;
                }
                let group = &built[start..i];
                let root = self.rows[group[0].row].id;
                let unread = group.iter().any(|l| self.rows[l.row].flags & store::SEEN == 0);
                // The earliest input row determines the thread's sorted position.
                let lead = (group.len() > 1).then(|| group.iter().map(|l| l.row).min().unwrap_or(group[0].row));
                if group.len() > 1 && self.folded.contains(&root) {
                    out.push(ListLine { row: group[0].row, depth: 0, count: group.len(), collapsed: true, thread_unread: unread, root, lead });
                } else {
                    out.extend(group.iter().enumerate().map(|(k, l)| ListLine {
                        row: l.row,
                        depth: l.depth,
                        count: l.count,
                        collapsed: false,
                        thread_unread: unread,
                        root,
                        lead: if k == 0 { lead } else { None },
                    }));
                }
            }
            self.lines = out;
        }
        if let Some(id) = keep
            && let Some(i) = self.lines.iter().position(|l| self.rows[l.row].id == id)
        {
            self.sel = i;
        }
        self.sel = self.sel.min(self.lines.len().saturating_sub(1));
    }

    fn folder_label(&self, fid: i64) -> String {
        self.folders
            .iter()
            .find(|f| f.id == fid)
            .map(|f| {
                let label = self.cfg.account_label(&f.account);
                if f.special.as_deref() == Some("inbox") { label.to_owned() } else { format!("{label}/{}", f.name) }
            })
            .unwrap_or_default()
    }

    fn account_of(&self, fid: i64) -> Option<String> {
        self.folders.iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }


    fn select(&mut self, i: usize) -> Result<()> {
        if self.lines.is_empty() {
            self.preview = None;
            return Ok(());
        }
        self.sel = i.min(self.lines.len() - 1);
        self.show_preview(false)
    }

    /// Show the selected message, asking the engine for the body if needed.
    fn show_preview(&mut self, refresh: bool) -> Result<()> {
        let Some(row) = self.cur().cloned() else { self.preview = None; return Ok(()) };
        let same = self.preview.as_ref().is_some_and(|p| p.id == row.id);
        if same && !refresh {
            return Ok(());
        }
        let raw = self.store.load_body(row.id).inspect_err(|_| self.preview = None)?;
        if raw.is_none()
            && let Some(acct) = self.account_of(row.folder_id)
        {
            self.engine.send(&acct, Cmd::FetchBody(row.id));
        }
        // Decrypt only in memory. Reserve terminal passphrase prompts for the explicit decrypt
        // command.
        let opened = raw.as_deref().map(thurn_core::crypto::open_quiet);
        if opened.as_ref().is_some_and(|o| o.report.partial)
            && let Some(acct) = self.account_of(row.folder_id)
        {
            self.engine.send(&acct, Cmd::Complete(row.id));  // A partial message lacks the original bytes needed to verify a signature.
        }
        let shown = opened.as_ref().and_then(|o| o.display.as_deref()).or(raw.as_deref());
        let mut report = opened.as_ref().map(|o| o.report.lines()).unwrap_or_default();
        if let Some(note) = row.draft_schedule.and_then(|s| s.notice()) {
            report.insert(0, (thurn_core::crypto::Tone::Warn, note.into()));
        }
        // Use outer headers for checks even when the displayed body was decrypted.
        let mut verified = None;
        if let Some(r) = raw.as_deref() {
            let history = self.contacts.history();
            match thurn_core::checks::get(&self.store, &self.cfg, &history, row.id, r) {
                Ok(c) => {
                    for f in c.findings {
                        if f.level == 0 {
                            verified = Some(f.text);
                        } else {
                            report.push((f.tone, f.text));
                        }
                    }
                    if let Some(rr) = self.cur_mut() {
                        rr.check = c.level;
                    }
                }
                Err(e) => log::warn!("checks: {e:#}"),
            }
        }
        let sealed = opened.as_ref().is_some_and(|o| o.report.decrypt_error.is_some() || o.report.locked);
        let width = self.preview_w.max(20);
        // Preserve the display choice while viewing the same message.
        let choice = match &self.preview {
            Some(p) if same => p.choice,
            _ => self.cfg.view.default.choice().0,
        };
        let mime = shown.map(thurn_core::attachments::PreviewMime::for_index);
        let body = match &mime {
            Some(mime) if !sealed => thurn_render::render_message(mime.raw(), width as usize, choice),
            _ => thurn_render::Shown::default(),
        };
        let (lines, switch_line) = render_message(&row, mime.as_ref(), &report, sealed, &self.folder_label(row.folder_id), &body, verified.as_deref());
        let (scroll, mut read_timer) = match (&self.preview, same) {
            (Some(p), true) => (p.scroll, p.read_timer),
            _ => (0, ReadTimer::WaitingForBody),
        };
        if matches!(read_timer, ReadTimer::WaitingForBody) && shown.is_some() {
            read_timer = ReadTimer::Shown(Instant::now());
        }
        let locked = opened.as_ref().is_some_and(|o| o.report.locked);
        let unknown_keys = opened.as_ref().map(|o| o.report.unknown_pgp_keys()).unwrap_or_default();
        let decrypted = opened.as_ref().is_some_and(|o| o.report.encrypted.is_some());
        self.preview = Some(Preview {
            id: row.id,
            locked,
            unknown_keys,
            rows: 0,
            rows_width: 0,
            links: body.rendered.links,
            width,
            decrypted,
            choice,
            html: body.html,
            switch_line,
            switch_row: None,
            lines,
            scroll,
            read_timer,
        });
        Ok(())
    }

    /// Show the text or the HTML version of the message in the preview.
    fn choose_version(&mut self, html: bool) -> Result<()> {
        let Some(p) = &mut self.preview else { return Ok(()) };
        if p.switch_line.is_none() {
            self.status = "this message has only one version".into();
            return Ok(());
        }
        p.choice = if html { thurn_render::Choice::Html } else { thurn_render::Choice::Text };
        p.scroll = 0;
        self.show_preview(true)
    }

    /// Generate a standalone browser page with remote resources and link navigation disabled.
    fn view_in_browser(&mut self) {
        let Some(p) = &self.preview else { return };
        if p.decrypted {
            (self.status, self.error) = ("Browser preview is unavailable for encrypted messages.".into(), true);
            return;
        }
        let id = p.id;
        let result = (|| -> Result<std::path::PathBuf> {
            let raw = self.store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
            let html = thurn_render::bodies(&raw).html.ok_or_else(|| anyhow::anyhow!("this message has no HTML version"))?;
            let subject = self.cur().map(|r| r.subject.clone()).unwrap_or_default();
            let page = thurn_render::browser::sanitize(&html, &subject, &thurn_render::inline_parts(&raw));
            let dir = self.paths.tmp();
            let file = thurn_core::PrivateText::create(&self.paths, "view", "html", &page)?;
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(3600));
                if old && e.file_name().to_string_lossy().ends_with(".html") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            thurn_core::attachments::open_path(file.path())?;
            Ok(file.keep())
        })();
        match result {
            Ok(_) => (self.status, self.error) = ("Opened a local copy in your browser.".into(), false),
            Err(e) => (self.status, self.error) = (format!("{e:#}"), true),
        }
    }

    /// Put text on the clipboard through the terminal (OSC 52): no other
    /// program involved, works over ssh, supported by kitty and most others.
    fn copy(&mut self, text: &str) {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(text);
        let mut out = std::io::stdout();
        let _ = std::io::Write::write_all(&mut out, format!("\x1b]52;c;{b64}\x07").as_bytes());
        let _ = std::io::Write::flush(&mut out);
        self.status = format!("copied: {}", fit(text, 80).trim_end());
        self.error = false;
    }

    fn ask_unlock(&mut self) {
        match &self.preview {
            Some(p) if p.locked => self.unlock = Some(p.id),
            _ => self.status = "nothing to decrypt".into(),
        }
    }

    fn maybe_mark_read(&mut self) {
        let Some(p) = &self.preview else { return };
        let ReadTimer::Shown(at) = p.read_timer else { return };
        if at.elapsed() < self.cfg.view.mark_read_delay() {
            return;
        }
        let id = p.id;
        if let Some(row) = self.cur_mut()
            && row.id == id
            && row.flags & store::SEEN == 0
        {
            row.flags |= store::SEEN;
            let (id, fid) = (row.id, row.folder_id);
            if let Some(acct) = self.account_of(fid) {
                self.engine.send(&acct, Cmd::SetFlag { id, flag: store::SEEN, on: true });
            }
        }
    }

    fn toggle_flag(&mut self, flag: u8) {
        let Some(row) = self.cur_mut() else { return };
        let on = row.flags & flag == 0;
        row.flags ^= flag;
        let (id, fid) = (row.id, row.folder_id);
        if let Some(acct) = self.account_of(fid) {
            self.engine.send(&acct, Cmd::SetFlag { id, flag, on });
        }
        if flag == store::SEEN
            && let Some(p) = &mut self.preview
        {
            // Suppress automatic read marking after an explicit mark-unread action.
            p.read_timer = ReadTimer::Suppressed;
        }
    }


    /// Returns false to quit.
    fn on_key(&mut self, k: KeyEvent) -> Result<bool> {
        if self.compose_result.is_some() {
            if k.code == KeyCode::Esc || (k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('c' | 'q'))) {
                self.stop_waiting();
            }
            return Ok(true);
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(c) = &mut self.composer {
            let o = c.key(&self.cfg, k);
            self.compose_outcome(o);
            return Ok(true);
        }
        if let Some(c) = &mut self.calendar {
            if let crate::calendar_tui::Outcome::Close = c.key(k)
                && let Some(jobs) = self.calendar.take().and_then(|c| c.into_jobs())
            {
                self.background.push(jobs);
            }
            return Ok(true);
        }
        if let Some(p) = &mut self.people {
            match p.key(k) {
                crate::contacts_tui::Outcome::Stay => {}
                crate::contacts_tui::Outcome::Close => {
                    if let Some(jobs) = self.people.take().and_then(|p| p.into_jobs()) {
                        self.background.push(jobs);
                    }
                }
                crate::contacts_tui::Outcome::Write(to) => self.write_to(to)?,
            }
            return Ok(true);
        }
        if let Some(input) = &mut self.input {
            match k.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let q = std::mem::take(input);
                    self.input = None;
                    self.load_view(self.view, (!q.trim().is_empty()).then_some(q), true)?;
                    self.select(0)?;
                    self.focus = Focus::List;
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if ctrl => input.clear(),
                KeyCode::Char(c) => input.push(c),
                _ => {}
            }
            return Ok(true);
        }
        if let Some(ov) = self.overlay.take() {
            self.overlay = self.overlay_key(ov, k)?;
            return Ok(true);
        }
        if let Some(sel) = self.accounts {
            let n = self.account_count();
            let name = self.cfg.accounts.iter().map(|a| &a.name).chain(self.cfg.dav.iter().map(|a| &a.name)).chain(self.cfg.local.iter().map(|a| &a.name)).nth(sel).cloned();
            match k.code {
                KeyCode::Esc | KeyCode::Char('A') | KeyCode::Char('q') => self.accounts = None,
                KeyCode::Char('j') | KeyCode::Down => self.accounts = Some((sel + 1).min(n.saturating_sub(1))),
                KeyCode::Char('k') | KeyCode::Up => self.accounts = Some(sel.saturating_sub(1)),
                KeyCode::Char('t') => self.account_action = name.map(AccountAction::Test),
                KeyCode::Char('e') => self.account_action = Some(AccountAction::EditConfig),
                KeyCode::Char('a') => self.account_action = Some(AccountAction::Add),
                KeyCode::Char('d') => self.account_action = name.map(AccountAction::Remove),
                _ => {}
            }
            return Ok(true);
        }
        use thurn_core::actions::Target;
        let on_message = self.focus != Focus::Folders;
        match k.code {
            KeyCode::Char('?') => self.overlay = Some(Overlay::Help),
            KeyCode::Char('T') => {
                self.threaded = !self.threaded;
                self.save_ui_state();
                let keep = self.cur().map(|r| r.id);
                self.rebuild_lines(keep);
                self.status = if self.threaded { "threaded view".into() } else { "flat view".into() };
            }
            KeyCode::Char('S') if self.query.is_some() => {
                let words = self.query.as_deref().and_then(|q| thurn_core::search::parse(q).ok()).map(|q| q.text).unwrap_or_default();
                if words.is_empty() {
                    self.status = "server search needs words (filters apply locally)".into();
                } else {
                    for a in &self.cfg.accounts {
                        self.engine.send(&a.name, Cmd::ServerSearch(words.clone()));
                    }
                }
            }
            KeyCode::Char('d') if on_message => self.confirm_delete(),
            KeyCode::Char('e') if on_message => self.act(Target::Archive),
            KeyCode::Char('M') if on_message => self.open_move(),
            KeyCode::Char('v') if on_message => self.open_attachments()?,
            KeyCode::Char('D') if on_message => self.ask_unlock(),
            KeyCode::Char('H') if on_message => {
                let html = self.preview.as_ref().is_some_and(|p| p.html);
                self.choose_version(!html)?;
            }
            KeyCode::Char('L') if on_message => match &self.preview {
                Some(p) if !p.links.is_empty() => self.overlay = Some(Overlay::Links { items: p.links.clone(), sel: 0 }),
                _ => self.status = "no links in this message".into(),
            },
            KeyCode::Char('B') if on_message => self.view_in_browser(),
            KeyCode::Char('K' | 'k') if on_message && (ctrl || (k.code == KeyCode::Char('K') && self.focus != Focus::Preview)) => match &self.preview {
                Some(p) if !p.unknown_keys.is_empty() => self.fetch_keys = Some(p.unknown_keys.clone()),
                _ => self.status = "No missing signing key for this message".into(),
            },
            KeyCode::Char('1') => self.cycle_sort(Col::From)?,
            KeyCode::Char('2') => self.cycle_sort(Col::Subject)?,
            KeyCode::Char('3') => self.cycle_sort(Col::Date)?,
            KeyCode::Char('4') => self.cycle_sort(Col::Mailbox)?,
            KeyCode::Char('z') if on_message => self.toggle_fold(),
            KeyCode::Char('A') => self.accounts = Some(0),
            KeyCode::Char('C') => self.calendar = Some(crate::calendar_tui::CalendarView::new(&self.cfg, &self.paths)),
            KeyCode::Char('P') => self.people = Some(crate::contacts_tui::ContactsView::new(&self.cfg, &self.paths, self.contacts.clone())),
            KeyCode::Char('q') | KeyCode::Char('c') if (k.code == KeyCode::Char('q') || ctrl) && !self.detached.is_empty() && !self.quit_armed => {
                self.quit_armed = true;
                (self.status, self.error) = ("A send or save is still running; quitting now could lose it. Press q again to quit anyway.".into(), true);
            }
            KeyCode::Char('q') => return Ok(false),
            KeyCode::Char('c') if ctrl => return Ok(false),
            KeyCode::Char('n') if ctrl => self.toggle_folders(),
            KeyCode::Char('t') => self.toggle_folders(),
            KeyCode::Char('/') => self.input = Some(String::new()),
            KeyCode::Char('$') => {
                self.engine.sync_now();
                self.status = "syncing…".into();
            }
            KeyCode::Char('m') => self.start_compose(None)?,
            KeyCode::Char('r') if self.focus != Focus::Folders => self.start_compose(Some(ReplyMode::Reply))?,
            KeyCode::Char('a') if self.focus != Focus::Folders => self.start_compose(Some(ReplyMode::All))?,
            KeyCode::Char('f') if self.focus != Focus::Folders => self.start_compose(Some(ReplyMode::Forward))?,
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::BackTab => {
                self.cycle_focus();
                self.cycle_focus();
            }
            _ => match self.focus {
                Focus::Folders => self.folder_key(k)?,
                Focus::List => self.list_key(k)?,
                Focus::Preview => self.preview_key(k)?,
            },
        }
        Ok(true)
    }

    /// Hide the selected message immediately while the engine updates its server folder.
    fn act(&mut self, target: thurn_core::actions::Target) {
        let Some(row) = self.cur().cloned() else { return };
        self.act_on(&row, target);
    }

    fn act_on(&mut self, row: &Row, target: thurn_core::actions::Target) {
        let Some(acct) = self.account_of(row.folder_id) else { return };
        self.engine.send(&acct, Cmd::Act { id: row.id, source: row.folder_id, target });
        if let Some(i) = self.rows.iter().position(|r| r.id == row.id) {
            self.rows.remove(i);
        }
        self.rebuild_lines(None);
        self.preview = None;
        self.status = "working…".into();
        self.soft(|a| a.show_preview(false));
    }

    fn confirm_delete(&mut self) {
        let Some(row) = self.cur() else { return };
        let forever = self.folders.iter().any(|f| f.id == row.folder_id && f.special.as_deref() == Some("trash"));
        self.overlay = Some(Overlay::ConfirmDelete { row: row.clone(), forever });
    }

    fn open_move(&mut self) {
        let Some(row) = self.cur() else { return };
        let Some(account) = self.account_of(row.folder_id) else { return };
        let mut folders: Vec<String> = self
            .folders
            .iter()
            .filter(|f| f.account == account && f.selectable && f.id != row.folder_id)
            .map(|f| f.name.clone())
            .collect();
        folders.sort_by_key(|n| n.to_lowercase());
        self.overlay = Some(Overlay::Move { account, folders, filter: String::new(), sel: 0 });
    }

    fn open_attachments(&mut self) -> Result<()> {
        let Some(row) = self.cur().cloned() else { return Ok(()) };
        let Some(raw) = self.store.load_body(row.id)? else {
            if let Some(acct) = self.account_of(row.folder_id) {
                self.engine.send(&acct, Cmd::FetchBody(row.id));
            }
            self.status = "message is still downloading — try again in a moment".into();
            return Ok(());
        };
        let items = thurn_core::attachments::list(&raw);
        if items.is_empty() {
            self.status = "no attachments".into();
        } else {
            self.overlay = Some(Overlay::Attach { id: row.id, items, sel: 0 });
        }
        Ok(())
    }

    fn use_attachment(&mut self, raw: Vec<u8>, index: usize, name: &str, open: bool, confirmed: bool) -> Result<Option<Overlay>> {
        use thurn_core::{attachments, filters};
        let access = filters::attachment_access(&Config::load(&self.paths.config_file)?, &self.paths, &self.store, &raw)?;
        if access == filters::AttachmentAccess::ConfirmUnscanned && !confirmed {
            return Ok(Some(Overlay::ConfirmAttachment { raw, index, name: name.to_owned(), open }));
        }
        self.status = if open {
            format!("opened {}", attachments::open(&raw, index, &self.paths.tmp())?.display())
        } else {
            format!("saved {}", attachments::save(&raw, index, &attachments::download_dir())?.display())
        };
        self.error = false;
        Ok(None)
    }

    /// Keys while an overlay is open. Returns the overlay if it stays open.
    fn overlay_key(&mut self, ov: Overlay, k: KeyEvent) -> Result<Option<Overlay>> {
        use thurn_core::attachments;
        Ok(match ov {
            Overlay::Help => None,
            Overlay::ConfirmAttachment { raw, index, open, .. } => {
                if matches!(k.code, KeyCode::Char('y' | 'Y')) {
                    let result = self.use_attachment(raw, index, "", open, true);
                    if let Err(e) = result { (self.status, self.error) = (format!("{e:#}"), true); }
                }
                None
            }
            Overlay::ConfirmDelete { row, forever } => {
                if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter) {
                    let current = self.store.row(row.id)?;
                    let still_present = self.rows.iter().any(|r| r.id == row.id)
                        && current.is_some_and(|r| r.folder_id == row.folder_id && r.message_id == row.message_id && r.subject == row.subject && r.date == row.date);
                    if still_present && forever == (self.store.folder_special(row.folder_id)?.as_deref() == Some("trash")) {
                        self.act_on(&row, thurn_core::actions::Target::Trash);
                    } else {
                        self.status = "Message changed. Deletion cancelled.".into();
                    }
                } else {
                    self.status = "not deleted".into();
                }
                None
            }
            Overlay::Move { account, folders, mut filter, mut sel } => {
                let matches: Vec<&String> =
                    folders.iter().filter(|f| f.to_lowercase().contains(&filter.to_lowercase())).collect();
                match k.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Enter => {
                        if let Some(name) = matches.get(sel) {
                            let name = (*name).clone();
                            self.act(thurn_core::actions::Target::Folder(name));
                        }
                        return Ok(None);
                    }
                    KeyCode::Down => sel = (sel + 1).min(matches.len().saturating_sub(1)),
                    KeyCode::Up => sel = sel.saturating_sub(1),
                    KeyCode::Backspace => {
                        filter.pop();
                        sel = 0;
                    }
                    KeyCode::Char(c) => {
                        filter.push(c);
                        sel = 0;
                    }
                    _ => {}
                }
                Some(Overlay::Move { account, folders, filter, sel })
            }
            Overlay::Links { items, mut sel } => {
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('L') => return Ok(None),
                    KeyCode::Char('j') | KeyCode::Down => sel = (sel + 1).min(items.len() - 1),
                    KeyCode::Char('k') | KeyCode::Up => sel = sel.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char('c') | KeyCode::Char('y') => {
                        let t = items[sel].target.clone();
                        self.copy(&t);
                    }
                    KeyCode::Char('o') => {
                        let t = items[sel].url.clone();
                        self.copy(&t);
                    }
                    _ => {}
                }
                Some(Overlay::Links { items, sel })
            }
            Overlay::Attach { id, items, mut sel } => {
                if k.code == KeyCode::Char('o') && attachments::save_only(&items[sel].name, &items[sel].content_type) {
                    (self.status, self.error) = (attachments::SAVE_ONLY.to_owned(), true);
                    return Ok(Some(Overlay::Attach { id, items, sel }));
                }
                if matches!(k.code, KeyCode::Enter | KeyCode::Char('s') | KeyCode::Char('o')) && (items[sel].on_server
                    || (self.cfg.filters.virus != thurn_core::config::ClamMode::Off && items.iter().any(|a| a.on_server))) {
                    if let Some(loc) = self.store.location(id)? {
                        self.engine.send(&loc.account, Cmd::Complete(id));
                    }
                    self.status = format!("downloading {} — one moment, then press the key again", items[sel].name);
                    return Ok(Some(Overlay::Attach { id, items, sel }));
                }
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                    KeyCode::Char('j') | KeyCode::Down => sel = (sel + 1).min(items.len() - 1),
                    KeyCode::Char('k') | KeyCode::Up => sel = sel.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char('s' | 'o') => {
                        let result = (|| {
                            let raw = self.store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("message is gone"))?;
                            let latest = attachments::list(&raw);
                            let pos = attachment_position(&items, sel, &latest)
                                .ok_or_else(|| anyhow::anyhow!("Attachment changed. Reopen the list to select a file."))?;
                            self.use_attachment(raw, latest[pos].index, &latest[pos].name, k.code == KeyCode::Char('o'), false)
                        })();
                        match result {
                            Ok(Some(question)) => return Ok(Some(question)),
                            Ok(None) => {}
                            Err(e) => (self.status, self.error) = (format!("{e:#}"), true),
                        }
                    }
                    _ => {}
                }
                Some(Overlay::Attach { id, items, sel })
            }
        })
    }

    fn toggle_fold(&mut self) {
        let Some(line) = self.lines.get(self.sel).cloned() else { return };
        if line.count < 2 {
            return;
        }
        if !self.folded.remove(&line.root) {
            self.folded.insert(line.root);
        }
        let keep = Some(line.root);
        self.rebuild_lines(keep);
    }

    /// A new message to someone from the Contacts screen (which stays
    /// open underneath and comes back when the message is sent or closed).
    fn write_to(&mut self, to: thurn_core::compose::Addr) -> Result<()> {
        let Some(account) = self.cfg.mail_accounts().next().map(|a| a.name.clone()) else {
            self.status = "Add a mail account to compose a message.".into();
            return Ok(());
        };
        let mut d = thurn_core::compose::Draft::new(&self.cfg, &account)?;
        d.to = vec![to];
        let contacts = self.contacts.clone();
        self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, d, None, None, contacts));
        Ok(())
    }

    fn start_compose(&mut self, mode: Option<ReplyMode>) -> Result<()> {
        use thurn_core::compose::{Draft, OriginalMessage, ReplyKind};
        let row = self.cur().cloned();
        let Some(account) = row.as_ref().and_then(|r| self.account_of(r.folder_id)).or_else(|| self.cfg.mail_accounts().next().map(|a| a.name.clone())) else {
            self.status = "Add a mail account to compose a message.".into();
            return Ok(());
        };
        let Some(mode) = mode else {
            let contacts = self.contacts.clone();
            self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, Draft::new(&self.cfg, &account)?, None, None, contacts));
            return Ok(());
        };
        let Some(row) = row else { return Ok(()) };
        let Some(raw) = self.store.load_body(row.id)? else {
            self.engine.send(&account, Cmd::FetchBody(row.id));
            self.status = "message is still downloading — try again in a moment".into();
            return Ok(());
        };
        if thurn_core::crypto::open_quiet(&raw).report.locked {
            self.status = "decrypt it first: D (asks for your passphrase)".into();
            return Ok(());
        }
        if mode == ReplyMode::Forward && self.store.is_partial(row.id)? {
            self.engine.send(&account, Cmd::Complete(row.id));
            self.status = "downloading the attachments first — press f again in a moment".into();
            return Ok(());
        }
        let folder_role = self.store.folder_special(row.folder_id)?;
        let draft = match mode {
            ReplyMode::Forward => Draft::forward(&self.cfg, &account, &raw),
            ReplyMode::Reply | ReplyMode::All => {
                let kind = if mode == ReplyMode::All { ReplyKind::All } else { ReplyKind::Sender };
                Draft::reply(&self.cfg, &account, folder_role.as_deref(), &raw, kind).map(|mut d| {
                    d.answers = Some(row.id);
                    d
                })
            }
        };
        let kind = match mode {
            ReplyMode::Reply => Some(ReplyKind::Sender),
            ReplyMode::All => Some(ReplyKind::All),
            ReplyMode::Forward => None,
        };
        match draft {
            Ok(d) => {
                let contacts = self.contacts.clone();
                self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, d, Some(OriginalMessage { account, folder_role, raw }), kind, contacts));
            }
            Err(e) => (self.status, self.error) = (format!("{e:#}"), true),
        }
        Ok(())
    }

    fn compose_outcome(&mut self, o: crate::compose_tui::Outcome) {
        use crate::compose_tui::Outcome;
        match o {
            Outcome::Nothing => {}
            Outcome::External => self.external_edit = true,
            Outcome::Cancel => {
                self.composer = None;
                self.status = "discarded".into();
            }
            Outcome::Postpone(d) => {
                self.submit_compose(*d, thurn_core::send::ComposeAction::Save);
            }
            Outcome::Send(d) => {
                let warned = std::mem::take(&mut self.attach_warned);
                if let Err(e) = d.check() {
                    if let Some(c) = &mut self.composer {
                        c.say(format!("cannot send: {e:#}"), true);
                    }
                } else if !warned && let Some(w) = d.forgotten_attachment() {
                    self.attach_warned = true;
                    if let Some(c) = &mut self.composer {
                        c.say(format!("it says “{w}” but nothing is attached — Send again to send anyway"), true);
                    }
                } else if d.send_at.is_some() {
                    self.submit_compose(*d, thurn_core::send::ComposeAction::Schedule);
                } else if thurn_core::crypto::needs_unlock(&d.security, &d.from.email) {
                    self.send_after_unlock = Some(*d);  // Release the terminal before prompting for a passphrase.
                } else {
                    self.send_now(*d);
                }
            }
        }
    }

    fn send_now(&mut self, d: thurn_core::compose::Draft) {
        self.submit_compose(d, thurn_core::send::ComposeAction::Send);
    }

    fn submit_compose(&mut self, draft: thurn_core::compose::Draft, action: thurn_core::send::ComposeAction) {
        if self.detached.iter().any(|d| d.compose_id == draft.compose_id) {
            if let Some(c) = &mut self.composer {
                c.say("This message is still being saved. Try again when that finishes (see the status line).", true);
            }
            return;
        }
        if let Some(c) = &mut self.composer { c.say("Working… (Esc stops waiting)", false); }
        self.compose_id = draft.compose_id.clone();
        self.compose_action = Some(action);
        self.compose_result = Some(self.engine.compose(draft, action));
    }

    /// Escape releases the TUI while the engine finishes. Hide a pending send to prevent
    /// duplicate submission and reopen it on failure. A pending save keeps the editor visible and
    /// serializes later saves.
    fn stop_waiting(&mut self) {
        use thurn_core::send::ComposeAction;
        let Some(rx) = self.compose_result.take() else { return };
        let compose_id = std::mem::take(&mut self.compose_id);
        let editor = match self.compose_action.take() {
            Some(ComposeAction::Save) => {
                if let Some(c) = &mut self.composer {
                    c.say("Stopped waiting for the save; the mail engine still finishes it (the result shows in the status line).", true);
                }
                None
            }
            _ => {
                (self.status, self.error) = ("Stopped waiting; the mail engine still finishes the send. If it fails, the message reopens in its editor.".into(), false);
                self.composer.take()
            }
        };
        self.detached.push(Detached { rx, compose_id, editor });
    }

    /// Runs in the plain terminal. Returns true if the config changed.
    fn run_account_action(&mut self, action: AccountAction) -> bool {
        use crate::accounts_ui::{self, Args};
        let args = |pos: Vec<String>| Args { flags: Default::default(), switches: vec![], positional: pos };
        let result = match action {
            AccountAction::EditConfig => thurn_core::accounts::edit_config(&self.paths.config_file, crate::compose_ui::run_editor),
            AccountAction::Test(name) => accounts_ui::test(&self.cfg, &self.paths, Some(&name)).map(|_| false),
            AccountAction::Add => accounts_ui::add(&self.paths, &args(vec![])).map(|_| true),
            AccountAction::Remove(name) => accounts_ui::remove(&self.paths, &args(vec![name])).map(|_| true),
        };
        match result {
            Ok(changed) => changed,
            Err(e) => {
                println!();
                println!("{e:#}");
                false
            }
        }
    }

    /// Reload the config and restart syncing with it.
    fn restart(&mut self) -> Result<()> {
        let cfg = Config::load_for_setup(&self.paths.config_file)?;
        let (tx, rx) = mpsc::channel();
        self.engine = Engine::start(&cfg, &self.paths, tx, false)?;
        self.rx = rx;
        self.cfg = cfg;
        self.contacts.reload(&self.paths);
        self.preview = None;
        self.accounts = self.accounts.map(|s| s.min(self.account_count().saturating_sub(1)));
        self.status = "config reloaded".into();
        self.reload_folders()?;
        self.reload_rows()?;
        self.show_preview(true)
    }

    fn toggle_folders(&mut self) {
        self.show_folders = !self.show_folders;
        self.save_ui_state();
        self.focus = if self.show_folders { Focus::Folders } else { Focus::List };
    }

    fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Folders => Focus::List,
            Focus::List => Focus::Preview,
            Focus::Preview if self.show_folders => Focus::Folders,
            Focus::Preview => Focus::List,
        };
    }

    fn folder_key(&mut self, k: KeyEvent) -> Result<()> {
        let n = self.tree.len();
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.tree_sel = (self.tree_sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => self.tree_sel = self.tree_sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.tree_sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.tree_sel = n.saturating_sub(1),
            KeyCode::Char('o') | KeyCode::Char(' ') => self.toggle_node(),
            KeyCode::Char('h') | KeyCode::Left => {
                let node = &self.tree[self.tree_sel];
                if node.has_children && !self.collapsed.contains(&node.key) {
                    self.toggle_node();
                } else if let Some(p) = (0..self.tree_sel).rev().find(|&i| self.tree[i].depth < node.depth) {
                    self.tree_sel = p;
                }
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                let node = &self.tree[self.tree_sel];
                if node.has_children && self.collapsed.contains(&node.key) {
                    self.toggle_node();
                } else if node.key.is_empty() || node.folder.is_some() {
                    self.load_view(node.folder.map_or(View::AllInboxes, View::Folder), None, true)?;
                    self.save_ui_state();
                    self.select(0)?;
                    if k.code == KeyCode::Enter {
                        self.focus = Focus::List;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn toggle_node(&mut self) {
        let node = &self.tree[self.tree_sel];
        if !node.has_children {
            return;
        }
        let key = node.key.clone();
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
        self.build_tree();
        self.save_ui_state();
    }

    fn list_key(&mut self, k: KeyEvent) -> Result<()> {
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.select(self.sel + 1)?,
            KeyCode::Char('k') | KeyCode::Up => self.select(self.sel.saturating_sub(1))?,
            KeyCode::PageDown => self.page(Pane::List, true)?,
            KeyCode::PageUp => self.page(Pane::List, false)?,
            KeyCode::Char('g') | KeyCode::Home => self.select(0)?,
            KeyCode::Char('G') | KeyCode::End => self.select(usize::MAX)?,
            KeyCode::Enter => {
                self.show_preview(false)?;
                self.focus = Focus::Preview;
            }
            KeyCode::Char(' ') => self.scroll_preview(self.preview_h as i32 - 2),
            KeyCode::Char('u') => self.toggle_flag(store::SEEN),
            KeyCode::Char('s') => self.toggle_flag(store::FLAGGED),
            KeyCode::Esc if self.query.is_some() => {
                self.load_view(self.view, None, false)?;
                self.select(self.sel)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn preview_key(&mut self, k: KeyEvent) -> Result<()> {
        let page = self.preview_h as i32 - 2;
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.scroll_preview(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_preview(-1),
            KeyCode::Char(' ') | KeyCode::PageDown => self.scroll_preview(page),
            KeyCode::Char('b') | KeyCode::PageUp => self.scroll_preview(-page),
            KeyCode::Char('g') | KeyCode::Home => self.scroll_preview(i32::MIN / 2),
            KeyCode::Esc | KeyCode::Char('h') => self.focus = Focus::List,
            KeyCode::Char('J') => self.select(self.sel + 1)?,
            KeyCode::Char('K') => self.select(self.sel.saturating_sub(1))?,
            KeyCode::Char('u') => self.toggle_flag(store::SEEN),
            KeyCode::Char('s') => self.toggle_flag(store::FLAGGED),
            _ => {}
        }
        Ok(())
    }

    fn scroll_preview(&mut self, by: i32) {
        if let Some(p) = &mut self.preview {
            // Clamp scrolling to the final screenful after layout.
            let rows = if p.rows > 0 { p.rows } else { p.lines.len() };
            p.scroll = (p.scroll as i32).saturating_add(by).clamp(0, max_scroll(rows, self.preview_h) as i32) as u16;
        }
    }


    fn draw(&mut self, f: &mut Frame) {
        self.hit.popup = None;
        self.hit.bars.clear();
        let [main, status] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
        let right = if self.show_folders {
            let [left, right] =
                Layout::horizontal([Constraint::Length(FOLDER_PANE), Constraint::Min(0)]).areas(main);
            self.draw_folders(f, left);
            right
        } else {
            self.hit.folders = None;
            main
        };
        self.hit.preview = Layout::vertical([Constraint::Percentage(40), Constraint::Min(0)]).areas::<2>(right)[1];
        let [list, preview] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Min(0)]).areas(right);
        self.draw_list(f, list);
        self.draw_preview(f, preview);
        self.draw_status(f, status);
        if let Some(c) = &mut self.calendar {
            c.draw(f, main);
        }
        if let Some(p) = &mut self.people {
            p.draw(f, main);
        }
        if let Some(c) = &mut self.composer {
            c.draw(f, main);
        }
        if let Some(sel) = self.accounts {
            self.draw_accounts(f, sel);
        }
        self.draw_overlay(f);
    }

    fn draw_overlay(&mut self, f: &mut Frame) {
        let Some(ov) = &self.overlay else { return };
        let first_item = match ov {
            Overlay::Move { .. } => 3,
            _ => 1,
        };
        let (title, lines): (String, Vec<Line>) = match ov {
            Overlay::Help => (" Keys (any key closes) ".into(), HELP.lines().map(|l| Line::raw(l.to_string())).collect()),
            Overlay::ConfirmAttachment { name, open, .. } => (
                format!(" {} {name}? ", if *open { "Open" } else { "Save" }),
                vec![Line::raw(thurn_core::filters::UNSCANNED_WARNING), Line::raw(" y  continue      any other key  cancel")],
            ),
            Overlay::ConfirmDelete { row, forever } => (
                if *forever { " Delete permanently? ".into() } else { " Delete? ".into() },
                vec![
                    Line::raw(format!(" {}", row.subject)),
                    Line::raw(""),
                    Line::raw(if *forever { " It's in Trash: it will be gone from the server." } else { " It goes to Trash." }),
                    Line::raw(""),
                    Line::styled(" y / Enter  delete      any other key  keep it", Style::new().fg(Color::Yellow)),
                ],
            ),
            Overlay::Move { account, folders, filter, sel } => {
                let matches: Vec<&String> =
                    folders.iter().filter(|n| n.to_lowercase().contains(&filter.to_lowercase())).collect();
                let mut lines = vec![Line::styled(format!(" filter: {filter}█"), Style::new().fg(Color::Cyan)), Line::raw("")];
                for (i, n) in matches.iter().enumerate().take(30) {
                    let style = if i == *sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
                    lines.push(Line::styled(format!(" {n}"), style));
                }
                lines.push(Line::styled(" type to filter  ↑↓ choose  Enter move  Esc cancel", Style::new().fg(Color::DarkGray)));
                (format!(" Move to ({}) ", self.cfg.account_label(account)), lines)
            }
            Overlay::Links { items, sel } => {
                let area = f.area();
                let w = area.width.saturating_sub(8).min(120) as usize - 2;
                let visible = (area.height as usize).saturating_sub(16).clamp(3, 30);
                let top = sel.saturating_sub(visible - 1);
                self.hit.popup_top = top;
                let mut lines: Vec<Line> = vec![];
                for (i, l) in items.iter().enumerate().skip(top).take(visible) {
                    let style = if i == *sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
                    let mark = if l.warnings.is_empty() { "  " } else { "⚠ " };
                    let text = if l.text.is_empty() { String::new() } else { format!("  “{}”", l.text) };
                    let row = format!(" {mark}[{}] {}{text}", l.n, if l.host.is_empty() { l.target.as_str() } else { l.host.as_str() });
                    lines.push(Line::styled(fit(&row, w), if l.warnings.is_empty() { style } else { style.fg(Color::Yellow) }));
                }
                if items.len() > visible {
                    lines.push(Line::styled(format!(" … {} links in all", items.len()), Style::new().fg(Color::DarkGray)));
                }
                let l = &items[*sel];
                let label = |k: &str| Span::styled(format!(" {k:<12}"), Style::new().fg(Color::DarkGray));
                lines.push(Line::raw(""));
                let (before, rest) = l.target.split_once(&l.host).filter(|_| !l.host.is_empty()).unwrap_or((l.target.as_str(), ""));
                let host_part = if rest.is_empty() && !l.target.contains(&l.host) { "" } else { l.host.as_str() };
                lines.push(Line::from(vec![
                    label("goes to"),
                    Span::raw(before.to_string()),
                    Span::styled(host_part.to_string(), Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                    Span::raw(rest.to_string()),
                ]));
                if let Some(u) = &l.host_unicode {
                    lines.push(Line::from(vec![label("site"), Span::raw(format!("{} (written as {u})", l.host))]));
                }
                if !l.wrappers.is_empty() {
                    lines.push(Line::from(vec![label("wrapped by"), Span::raw(l.wrappers.join(", "))]));
                    lines.push(Line::from(vec![label("as written"), Span::styled(l.url.clone(), Style::new().fg(Color::DarkGray))]));
                }
                if !l.text.is_empty() {
                    lines.push(Line::from(vec![label("text"), Span::raw(l.text.clone())]));
                }
                for wn in &l.warnings {
                    lines.push(Line::styled(format!(" ⚠ {wn}"), Style::new().fg(Color::Yellow)));
                }
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    " ↑↓ choose   Enter/c copy the address   o copy it as written   Esc close   (thurn never opens links)",
                    Style::new().fg(Color::DarkGray),
                ));
                (" Links ".into(), lines)
            }
            Overlay::Attach { items, sel, .. } => {
                let mut lines: Vec<Line> = items
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let style = if i == *sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
                        let note = if a.on_server { "  on server" } else { "" };
                        let restriction = if thurn_core::attachments::save_only(&a.name, &a.content_type) { "  save only" } else { "" };
                        Line::styled(format!(" {:<40} {:<28} {:>7} KB{note}{restriction}", fit(&a.name, 40), fit(&a.content_type, 28), a.size.div_ceil(1024)), style)
                    })
                    .collect();
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    format!(" Enter/s save to {}   o open   Esc close", thurn_core::attachments::download_dir().display()),
                    Style::new().fg(Color::DarkGray),
                ));
                (" Attachments ".into(), lines)
            }
        };
        let area = f.area();
        let w = area.width.saturating_sub(8).min(if matches!(self.overlay, Some(Overlay::Links { .. })) { 120 } else { 100 });
        let inner_w = w.saturating_sub(2).max(1) as usize;
        let rows: usize = lines.iter().map(|l| l.width().div_ceil(inner_w).max(1)).sum();
        let h = (rows as u16 + 2).min(area.height.saturating_sub(2));
        let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + 1, width: w, height: h };
        let block = Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(title);
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
        self.hit.popup = Some((r, r.y + first_item));
    }

    fn account_count(&self) -> usize {
        self.cfg.accounts.len() + self.cfg.dav.len() + self.cfg.local.len()
    }

    fn draw_accounts(&mut self, f: &mut Frame, sel: usize) {
        let area = f.area();
        let w = area.width.saturating_sub(8).min(110);
        let h = (self.account_count() as u16 * 2 + 4).min(area.height.saturating_sub(4));
        let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + 2, width: w, height: h };
        let mut lines = Vec::new();
        for (i, a) in self.cfg.accounts.iter().enumerate() {
            let ids = a.identities.iter().map(|i| i.address.as_str()).collect::<Vec<_>>().join(", ");
            let sending = match &a.smtp {
                _ if !a.mail_enabled => "mail disabled".into(),
                _ if a.sends_through_graph() => "Microsoft Graph".into(),
                Some(s) => format!("SMTP {}:{}", s.host, s.port()),
                None if a.is_jmap() => "JMAP submission".into(),
                None => "receive only".into(),
            };
            let style = if i == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {:<14} {}", a.label(), ids), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}   {sending}", a.server()), style));
        }
        for (i, d) in self.cfg.dav.iter().enumerate() {
            let style = if self.cfg.accounts.len() + i == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {}   {}", self.cfg.account_label(&d.name), d.kind.label()), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}   {}", d.user, d.url), style));
        }
        for local in &self.cfg.local {
            let style = if lines.len() / 2 == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {}   Local Maildir", self.cfg.account_label(&local.name)), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}", local.path.display()), style));
        }
        let visible = usize::from(h.saturating_sub(3)) / 2;
        let first = (sel + 1).saturating_sub(visible.max(1));
        self.hit.popup_top = first;
        let mut lines: Vec<_> = lines.into_iter().skip(first * 2).take(visible * 2).collect();
        lines.push(Line::styled(" t test   a add   e edit config   d remove   Esc close", Style::new().fg(Color::DarkGray)));
        let block = Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(" Accounts ");
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(lines).block(block), r);
        self.hit.popup = Some((r, r.y + 1));
    }

    fn pane(&self, title: String, focus: Focus) -> Block<'static> {
        let style = if self.focus == focus { Style::new().fg(Color::Cyan) } else { Style::new().fg(Color::DarkGray) };
        Block::new().borders(Borders::ALL).border_style(style).title(title)
    }

    fn draw_folders(&mut self, f: &mut Frame, area: Rect) {
        let block = self.pane(" Folders ".into(), Focus::Folders);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let h = inner.height as usize;
        let top = self.tree_sel.saturating_sub(h.saturating_sub(1));
        (self.hit.folders, self.hit.folders_top) = (Some(inner), top);
        let bar = Bar { pane: Pane::Folders, track: Rect { x: area.right().saturating_sub(1), ..inner }, total: self.tree.len(), view: h, offset: top };
        let w = inner.width as usize;
        let current = match self.view {
            View::AllInboxes => None,
            View::Folder(id) => Some(id),
        };
        let lines: Vec<Line> = self.tree[top..]
            .iter()
            .enumerate()
            .take(h)
            .map(|(i, n)| {
                let arrow = if !n.has_children {
                    "  "
                } else if self.collapsed.contains(&n.key) {
                    "▸ "
                } else {
                    "▾ "
                };
                let count = if n.unread > 0 { n.unread.to_string() } else { String::new() };
                let name_w = w.saturating_sub(count.len() + 3);
                let name = format!("{}{}{}", "  ".repeat(n.depth), arrow, n.label);
                let text = format!("{} {count}  ", fit(&name, name_w));
                let mut style = Style::new();
                if n.unread > 0 {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if n.folder.is_none() && !n.key.is_empty() {
                    style = style.fg(Color::Yellow);
                }
                let is_open = (n.key.is_empty() && current.is_none() && self.query.is_none())
                    || (n.folder.is_some() && n.folder == current);
                if is_open {
                    style = style.fg(Color::Cyan);
                }
                if top + i == self.tree_sel && self.focus == Focus::Folders {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                Line::styled(text, style)
            })
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
        bar.draw(f);
        self.hit.bars.push(bar);
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let title = match (&self.query, self.view) {
            (Some(q), _) => format!(" Search: {q} — {} results (S: ask the servers too, Esc clears) ", self.rows.len()),
            (None, View::AllInboxes) => format!(" All Inboxes — {} ", self.rows.len()),
            (None, View::Folder(id)) => format!(" {} — {} ", self.folder_label(id), self.rows.len()),
        };
        let block = self.pane(title, Focus::List);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let w = inner.width as usize;
        let show_mailbox = self.show_mailbox();
        let fixed = 2 + FROM_W + 1 + 1 + DATE_W + if show_mailbox { 1 + MAILBOX_W } else { 0 } + 2;
        let subj_w = w.saturating_sub(fixed).max(10);

        // Keep header hit targets aligned with the displayed sort indicators.
        let mut cells = vec![(Col::From, FROM_W), (Col::Subject, subj_w), (Col::Date, DATE_W)];
        if show_mailbox {
            cells.push((Col::Mailbox, MAILBOX_W));
        }
        let mut header = String::from("  ");
        let mut x = inner.x + 2;
        self.hit.list = inner;
        self.hit.cols.clear();
        for (col, width) in cells {
            let label = match self.sort {
                Some((c, asc)) if c == col => format!("{} {}", col.name(), if asc { "▲" } else { "▼" }),
                _ => col.name().to_string(),
            };
            header.push_str(&fit(&label, width));
            header.push(' ');
            self.hit.cols.push((x, x + width as u16, col));
            x += width as u16 + 1;
        }
        let mut lines = vec![Line::styled(header, Style::new().add_modifier(Modifier::UNDERLINED))];

        self.list_h = (inner.height as usize).saturating_sub(1);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + self.list_h {
            self.top = self.sel + 1 - self.list_h;
        }
        for (i, l) in self.lines.iter().enumerate().skip(self.top).take(self.list_h) {
            let r = &self.rows[l.row];
            let mark = if r.flags & store::FLAGGED != 0 {
                "⚑ "
            } else if r.flags & store::SEEN == 0 {
                "● "
            } else if r.flags & store::ANSWERED != 0 {
                "↩ "
            } else {
                "  "
            };
            let subject = r.display_subject();
            let subject = if l.collapsed {
                format!("[{}] {subject}", l.count)
            } else if l.depth > 0 {
                format!("{}└ {subject}", "  ".repeat(l.depth.min(8) as usize - 1))
            } else {
                subject.into_owned()
            };
            // Use the thread's sorting date on its summary row so dates follow the visible order.
            let by_date = matches!(self.sort, None | Some((Col::Date, _)));
            let date = match l.lead {
                Some(lead) if by_date => self.rows[lead].date,
                _ => r.date,
            };
            // Give security warnings priority over the new-sender marker.
            let sender = if r.check >= 2 {
                format!("⚠ {}", r.sender)
            } else if r.new_sender {
                format!("✱ {}", r.sender)
            } else {
                r.sender.clone()
            };
            let sender = fit(&sender, FROM_W);
            let mut text = format!(" {} {}", fit(&subject, subj_w), fit(&fmt_date(date), DATE_W));
            if show_mailbox {
                text.push(' ');
                text.push_str(&fit(&self.folder_label(r.folder_id), MAILBOX_W));
            }
            let mut style = Style::new();
            if r.flags & store::SEEN == 0 || (l.collapsed && l.thread_unread) {
                style = style.add_modifier(Modifier::BOLD);
            }
            if r.flags & store::FLAGGED != 0 {
                style = style.fg(Color::Red);
            }
            if i == self.sel {
                style = if self.focus == Focus::List {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style.bg(Color::DarkGray)
                };
            }
            let warn = match r.check {
                3 => style.fg(Color::Red),
                2 => style.fg(Color::Yellow),
                _ if r.new_sender => style.fg(Color::Cyan),
                _ => style,
            };
            lines.push(Line::from(vec![Span::styled(mark.to_string(), style), Span::styled(sender, warn), Span::styled(text, style)]));
        }
        f.render_widget(Paragraph::new(lines), inner);
        let track = Rect { x: area.right().saturating_sub(1), y: inner.y + 1, width: 1, height: inner.height.saturating_sub(1) };
        let bar = Bar { pane: Pane::List, track, total: self.lines.len(), view: self.list_h, offset: self.top };
        bar.draw(f);
        self.hit.bars.push(bar);
    }

    fn draw_preview(&mut self, f: &mut Frame, area: Rect) {
        let block = self.pane(String::new(), Focus::Preview);
        let inner = block.inner(area);
        self.preview_h = inner.height;
        self.preview_w = inner.width.saturating_sub(1);
        match &mut self.preview {
            Some(p) => {
                let body = Paragraph::new(p.lines.clone()).wrap(Wrap { trim: false });
                if p.rows_width != inner.width {
                    p.rows_width = inner.width;
                    p.rows = body.line_count(inner.width);
                    p.switch_row = p.switch_line.map(|i| wrapped_rows(&p.lines[..i], inner.width));
                }
                p.scroll = p.scroll.min(max_scroll(p.rows, inner.height));
                f.render_widget(body.block(block).scroll((p.scroll, 0)), area);
                let track = Rect { x: area.right().saturating_sub(1), width: 1, ..inner };
                let bar = Bar { pane: Pane::Preview, track, total: p.rows, view: inner.height as usize, offset: p.scroll as usize };
                bar.draw(f);
                self.hit.bars.push(bar);
            }
            None => f.render_widget(block, area),
        }
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        let line = if let Some(input) = &self.input {
            Line::from(vec![Span::styled("search: ", Style::new().fg(Color::Cyan)), Span::raw(input.clone()), Span::raw("█")])
        } else {
            let help = " ? help  q quit  m compose  r reply  a reply all  f forward  d delete  e archive  M move  v attachments  / search  T threads ";
            let help = if self.error { "" } else { help };
            let w = (area.width as usize).saturating_sub(help.len());
            let style = if self.error { Style::new().fg(Color::Red) } else { Style::new() };
            Line::from(vec![Span::styled(fit(&self.status, w), style), Span::styled(help, Style::new().fg(Color::DarkGray))])
        };
        f.render_widget(Paragraph::new(line), area);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    row: &Row,
    mime: Option<&thurn_core::attachments::PreviewMime<'_>>,
    security: &[(Tone, String)],
    locked: bool,
    mailbox: &str,
    shown: &thurn_render::Shown,
    verified: Option<&str>,
) -> (Vec<Line<'static>>, Option<usize>) {
    let (body, html, both) = (&shown.rendered, shown.html, shown.both);
    let label = |k: &str| Span::styled(format!("{k:<9}"), Style::new().fg(Color::DarkGray));
    let Some(mime) = mime else {
        return (vec![
            Line::from(vec![label("From:"), Span::raw(row.sender.clone())]),
            Line::from(vec![label("Subject:"), Span::styled(row.subject.clone(), Style::new().add_modifier(Modifier::BOLD))]),
            Line::raw(""),
            Line::styled("fetching message…", Style::new().fg(Color::DarkGray)),
        ], None);
    };
    let raw = mime.raw();
    let Some(msg) = MessageParser::default().parse(raw) else {
        return (vec![Line::raw("(unreadable message)")], None);
    };
    let addrs = |a: Option<&mail_parser::Address>| {
        a.map(|a| {
            a.iter()
                .map(|x| match (x.name(), x.address()) {
                    (Some(n), Some(e)) => format!("{n} <{e}>"),
                    (n, e) => n.or(e).unwrap_or("").to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
    };
    // Draw security findings outside the message body so sender content cannot imitate the report.
    let mut lines: Vec<Line<'static>> = security
        .iter()
        .map(|(tone, text)| {
            let (mark, color) = match tone {
                Tone::Good => ("✔ ", Color::Green),
                Tone::Warn => ("! ", Color::Yellow),
                Tone::Bad => ("✘ ", Color::Red),
            };
            Line::styled(format!("{mark}{text}"), Style::new().fg(Color::Black).bg(color))
        })
        .collect();
    let mut from = vec![label("From:"), Span::raw(addrs(msg.from()))];
    if let Some(v) = verified {
        let short = v.split_once(" (").map(|(_, r)| r.trim_end_matches(')')).unwrap_or(v);
        from.push(Span::styled(format!("   ✔ {short}"), Style::new().fg(Color::Green)));
    }
    lines.push(Line::from(from));
    let to = addrs(msg.to());
    if !to.is_empty() {
        lines.push(Line::from(vec![label("To:"), Span::raw(to)]));
    }
    let cc = addrs(msg.cc());
    if !cc.is_empty() {
        lines.push(Line::from(vec![label("Cc:"), Span::raw(cc)]));
    }
    lines.push(Line::from(vec![label("Date:"), Span::raw(fmt_date(row.date)), Span::styled(format!("   {mailbox}"), Style::new().fg(Color::DarkGray))]));
    lines.push(Line::from(vec![
        label("Subject:"),
        Span::styled(msg.subject().unwrap_or("").to_string(), Style::new().add_modifier(Modifier::BOLD)),
    ]));
    for o in thurn_core::partial::omitted(raw) {
        lines.push(Line::styled(
            format!("📎 {} ({} KB)  — on the server; v to fetch", thurn_core::attachments::display_name(&o.name, &o.content_type), o.size.div_ceil(1024)),
            Style::new().fg(Color::DarkGray),
        ));
    }
    // Ciphertext cannot supply attachment metadata before decryption.
    for (a, item) in msg.attachments().filter(|a| !locked && !a.is_content_type("message", "external-body")).zip(mime.attachments(&msg)) {
        let name = a.attachment_name().unwrap_or("(unnamed)");
        let is_invite = a.is_content_type("text", "calendar") || name.to_ascii_lowercase().ends_with(".ics");
        let note = if is_invite { "  — calendar invite, queued for your calendar (not answered)" } else { "" };
        lines.push(Line::styled(
            format!("📎 {name} ({} KB){note}", item.size.div_ceil(1024)),
            Style::new().fg(if is_invite { Color::Magenta } else { Color::Blue }),
        ));
    }
    let dim = Style::new().fg(Color::DarkGray);
    let mut switch_line = None;
    let n = body.links.len();
    if both && !locked {
        let on = Style::new().fg(Color::Black).bg(Color::Cyan);
        let off = Style::new().fg(Color::Gray).bg(Color::DarkGray);
        let why = match shown.auto_reason {
            Some(r) => format!("   {r} — showing the HTML"),
            None => String::new(),
        };
        let browser = if html { "   B: in the browser" } else { "" };
        switch_line = Some(lines.len());
        lines.push(Line::from(vec![
            Span::styled(SWITCH_TEXT, if html { off } else { on }),
            Span::raw(SWITCH_GAP),
            Span::styled(SWITCH_HTML, if html { on } else { off }),
            Span::styled(format!("{why}{browser}{}", links_note(n)), dim),
        ]));
    } else {
        let note = match (html, n) {
            (true, n) => format!("HTML message shown as text   B: in the browser{}", links_note(n)),
            (false, n) if n > 0 => links_note(n).trim_start().to_string(),
            _ => String::new(),
        };
        if !note.is_empty() && !locked {
            lines.push(Line::styled(note, dim));
        }
    }
    lines.push(Line::raw(""));
    if locked {
        lines.push(Line::raw("(encrypted)"));
    } else if body.lines.is_empty() {
        lines.push(Line::styled("(no text)", dim));
    }
    for l in &body.lines {
        let spans: Vec<Span<'static>> = l
            .iter()
            .map(|(t, k)| {
                let st = match k {
                    thurn_render::Kind::Plain => Style::new(),
                    thurn_render::Kind::Strong => Style::new().add_modifier(Modifier::BOLD),
                    thurn_render::Kind::Emphasis => Style::new().add_modifier(Modifier::ITALIC),
                    thurn_render::Kind::Code => Style::new().fg(Color::Gray),
                    thurn_render::Kind::Link(_) => Style::new().fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
                    thurn_render::Kind::Marker(_) => Style::new().fg(Color::Cyan),
                    thurn_render::Kind::Image => dim,
                };
                Span::styled(t.clone(), st)
            })
            .collect();
        lines.push(Line::from(spans));
    }
    (lines, switch_line)
}

const SWITCH_TEXT: &str = " Text ";
const SWITCH_GAP: &str = " ";
const SWITCH_HTML: &str = " HTML ";

fn links_note(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "   L: the link".into(),
        n => format!("   L: {n} links"),
    }
}

#[cfg(test)]
fn mailbox(dir: &std::path::Path) -> Result<App> {
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
    let mut app = new_app(toml::from_str("")?, paths)?;
    app.accounts = None;
    let fid = app.store.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
    app.folders = app.store.folders()?;
    for (uid, name) in [(1, "Zoe"), (2, "Amy"), (3, "Max")] {
        let raw = format!("From: {name} <{name}@example.org>\r\nSubject: {name}\r\n\r\n{}\r\nEND-MARKER\r\n", "word ".repeat(200));
        let header = store::parse_header(uid, raw.as_bytes(), Some(1000 - i64::from(uid)), raw.len() as u32, store::SEEN);
        app.store.insert_headers(fid, &[header])?;
        app.store.store_body(fid, uid, raw.as_bytes())?;
    }
    app.load_view(View::AllInboxes, Some("is:read".into()), true)?;
    Ok(app)
}

#[test]
fn server_results_keep_sort_and_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = mailbox(dir.path())?;
    for (asc, expected) in [(true, [2, 3, 1]), (false, [1, 3, 2])] {
        app.rows.retain(|r| r.id == 1);
        app.rebuild_lines(None);
        app.sort = Some((Col::From, asc));
        app.merge_found(vec![1, 2, 3, 3])?;
        assert_eq!(app.rows.iter().map(|r| r.id).collect::<Vec<_>>(), expected);
        assert_eq!(app.cur().unwrap().id, 1);
    }
    Ok(())
}

#[test]
fn preview_recovers_after_read_error_and_scrolls_to_last_line() -> Result<()> {
    use std::fs;
    let dir = tempfile::tempdir()?;
    let mut app = mailbox(dir.path())?;
    app.select(0)?;
    let path = app.store.file_path(2)?.unwrap();
    let backup = dir.path().join("backup");
    fs::rename(&path, &backup)?;
    fs::create_dir(&path)?;
    let key = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.soft(|a| a.on_key(key)), None);
    assert!(app.error && !app.status.is_empty() && app.preview.is_none());
    assert_eq!(app.cur().unwrap().id, 2);
    fs::remove_dir(&path)?;
    fs::rename(backup, path)?;
    app.body_ready(2)?;
    assert_eq!(app.preview.as_ref().unwrap().id, 2);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8))?;
    term.draw(|f| app.draw_preview(f, f.area()))?;
    app.scroll_preview(i32::MAX);
    term.draw(|f| app.draw_preview(f, f.area()))?;
    let screen: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
    assert!(screen.contains("END-MARKER"), "{screen}");
    assert!(app.soft(|a| a.load_view(a.view, Some("on:bad-date".into()), true)).is_none());
    assert_eq!(app.query.as_deref(), Some("is:read"));
    assert_eq!(app.cur().unwrap().id, 2);
    Ok(())
}

#[test]
#[ignore = "changes terminal modes and panics deliberately, run alone in a disposable terminal"]
fn panic_restores_terminal() -> Result<()> {
    for _ in 0..3 {
        let _term = term_init()?;
        term_restore();
    }
    let _term = term_init()?;
    assert!(std::panic::catch_unwind(|| panic!("terminal recovery test")).is_err());
    assert!(!ratatui::crossterm::terminal::is_raw_mode_enabled()?);
    Ok(())
}

#[test]
fn preview_rows_follow_word_wrapping() {
    assert_eq!(wrapped_rows(&[Line::raw("word ".repeat(20))], 12), 10);
}

#[test]
fn scroll_clamps_to_u16() {
    assert_eq!(max_scroll(10, 20), 0);
    assert_eq!(max_scroll(50, 10), 40);
    assert_eq!(max_scroll(90_000, 10), u16::MAX);
}

#[test]
fn scrollbar_survives_zero_height() {
    let bar = Bar { pane: Pane::List, track: Rect::new(0, 0, 1, 0), total: 10, view: 5, offset: 2 };
    assert_eq!(bar.offset_at(3), 2);
    assert_eq!(bar.thumb(), (0, 0));
}

#[test]
fn fit_pads_and_truncates() {
    assert_eq!(fit("abc", 5), "abc  ");
    assert_eq!(fit("abcdef", 4), "abc…");
    assert_eq!(fit("日本語テキスト", 6).width(), 6);
}

const HELP: &str = "\
 Navigation                         Messages
   j k  ↑ ↓      next / previous       m   new message
   PgUp PgDn     page                  r   reply      a  reply all   f  forward
   g G           first / last          d   move to Trash (permanent in Trash)
   Tab           next pane             e   archive
   Enter         open in preview       M   move to folder…
   Space         scroll preview        v   attachments (save / open)
   J K           next / previous       u   read / unread
                 (in preview)          s   flag
                                       D   decrypt (asks for your passphrase)
                                       Ctrl-K   look up a missing signing key
                                       L   inspect and copy link destinations
                                       H   switch between text and HTML
                                       B   open sanitized HTML in a browser
 Message checks: ✔ on From = your server verified the sender; yellow ⚠ = suspicious,
   red ⚠ = dangerous, cyan ✱ = first message from this sender (details above the
   headers); search is:suspicious is:dangerous is:new-sender is:spam is:virus
 Folders                            View
   ^n  t         show / hide pane      T   threaded / flat
   h l  Enter    collapse / expand           z   collapse / expand thread
                                       /   search (S includes server results)
                                       1-4 sort by From / Subject / Date / Mailbox
                                           (press again to reverse, then clear sorting)
 Other                                 Esc clear search
 Search: words  \"phrase\"  from: to: subject: filename: body:  is:unread is:flagged
         has:attachment  in:FOLDER  account:  after:2026-01  before:  newer:30d  larger:5M
   $   sync now     A  accounts     C  calendar     P  contacts     ?  this help     q  quit
   Mouse: click to select, double-click to activate, or use the wheel to scroll.
          Click an arrow to expand or collapse, a header to sort, or outside a popup to close it.
";
