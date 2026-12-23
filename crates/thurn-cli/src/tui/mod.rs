//! Terminal mail reader with folder navigation, a message list, and a preview pane.

use anyhow::Result;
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
use crate::text::fit;
pub(crate) use crate::text::fmt_date;
use thurn_base::Paths;
use thurn_app::config::Config;
use thurn_mail::crypto::Tone;
use thurn_store::store::{self, Folder, Row, Store};
use thurn_mail::sync::{Cmd, Engine, Event};

mod preview;
use preview::*;
mod mouse;
use mouse::*;
mod terminal;
use terminal::*;
mod overlay;
use overlay::{Overlay, attachment_position};
mod list;
use list::*;
mod compose;
use compose::*;
mod accounts;
use accounts::*;

const FOLDER_PANE: u16 = 30;
const FROM_W: usize = 26;
const DATE_W: usize = 16;
const MAILBOX_W: usize = 14;
const SEARCH_LIMIT: usize = 5000;

use thurn_store::folder_tree::Node;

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
    compose_action: Option<thurn_mail::send::ComposeAction>,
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
    background: Vec<crate::jobs::Jobs>,
    contacts: thurn_store::contacts::Book,
    /// Set by the background checker when it stored new results.
    checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Text width of the preview pane (set when drawn).
    preview_w: u16,
    /// A message to send once gpg-agent has the passphrase (screen suspended).
    send_after_unlock: Option<thurn_mail::compose::Draft>,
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
    search_generation: u64,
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
    let notice = thurn_mail::filters::Filters::detect(&cfg, &paths).startup_notice(&cfg);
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
        search_generation: 0,
        error: notice.is_some(),
        status: notice.unwrap_or_else(|| "starting sync…".into()),
        list_h: 20,
        preview_h: 20,
    })
}

pub fn run(cfg: Config, paths: Paths) -> Result<()> {
    let mut app = new_app(cfg, paths)?;
    #[cfg(unix)]
    thurn_store::store::privacy::upgrade_in_background(&app.paths);
    app.soft(App::reload_folders);
    app.load_ui_state();
    app.contacts.reload(&app.paths);
    let dirty = app.checks_dirty.clone();
    let checks = thurn_mail::checks::start_background(app.contacts.clone(), &app.paths, move || dirty.store(true, std::sync::atomic::Ordering::Relaxed));
    app.soft(|a| { a.reload_rows()?; a.select(0) });

    let mut term = term_init()?;
    let res = app.event_loop(&mut term, &checks);
    term_restore();
    res
}

impl App {
    fn soft<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Option<T> {
        work(self).map_err(|e| {
            log::warn!(detail:% = format_args!("{e:#}"); "Terminal UI operation failed");
            (self.status, self.error) = (format!("{e:#}"), true);
        }).ok()
    }

    fn event_loop(&mut self, term: &mut ratatui::DefaultTerminal, checks: &thurn_mail::checks::Background) -> Result<()> {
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
            self.poll_external(term)?;
            self.poll_account(term)?;
            self.poll_compose();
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
                    Event::Found { generation, ids } => { self.soft(|a| a.merge_found(generation, ids)); }
                    Event::Done(_) | Event::Mail(..) | Event::Calendar(_) => {}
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
            let updated = thurn_store::attachments::list(&raw);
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
        use thurn_mail::actions::Target;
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
                let resolved = self.cfg.resolve_search(self.query.as_deref().unwrap_or_default());
                let query = thurn_app::search::parse(&resolved)?;
                self.search_generation = self.search_generation.wrapping_add(1);
                if query.text.is_empty() {
                    self.status = "server search needs words (filters apply locally)".into();
                } else {
                    for a in query.server_accounts(&self.cfg) {
                        self.engine.send(&a.name, Cmd::ServerSearch {
                            generation: self.search_generation, words: query.text.clone(),
                        });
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
                self.engine.check_now(None, None);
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

    fn pane(&self, title: String, focus: Focus) -> Block<'static> {
        let style = if self.focus == focus { Style::new().fg(Color::Cyan) } else { Style::new().fg(Color::DarkGray) };
        Block::new().borders(Borders::ALL).border_style(style).title(title)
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
fn late_server_results_do_not_cross_searches() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = mailbox(dir.path())?;
    app.load_view(app.view, Some("alpha".into()), true)?;
    let old = app.search_generation;
    for query in ["beta", "alpha"] {
        app.load_view(app.view, Some(query.into()), true)?;
        app.merge_found(old, vec![1])?;
        assert!(app.rows.is_empty());
    }
    app.merge_found(app.search_generation, vec![1])?;
    assert_eq!(app.rows.len(), 1);
    Ok(())
}

#[test]
fn server_results_keep_sort_and_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = mailbox(dir.path())?;
    for (asc, expected) in [(true, [2, 3, 1]), (false, [1, 3, 2])] {
        app.rows.retain(|r| r.id == 1);
        app.rebuild_lines(None);
        app.sort = Some((Col::From, asc));
        app.merge_found(app.search_generation, vec![1, 2, 3, 3])?;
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
    assert_eq!(wrapped_rows(&[Line::raw("x".repeat(25))], 10), 3);
    assert_eq!(wrapped_rows(&[Line::raw("")], 10), 1);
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
