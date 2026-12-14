//! Terminal address book with incremental filtering, editing and message composition.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use crate::calendar_tui::{Jobs, sync_each, sync_result};
use thurn_core::Paths;
use thurn_core::addressbook::{self, Book, Entry};
use thurn_core::compose::Addr;
use thurn_core::config::Config;
use thurn_core::send::block_on;
use thurn_core::store::Store;
use thurn_dav::vcard::{self, Card};

pub enum Outcome {
    Stay,
    Close,
    Write(Addr),
}

struct Form {
    fields: [String; 3],
    book: usize,
    /// 0..3 the fields, 3 the address book
    at: usize,
}

const LABELS: [&str; 3] = ["Name", "Email", "Phone"];

pub struct ContactsView {
    paths: Paths,
    books: Vec<Book>,
    all: Vec<Entry>,
    /// what the filter leaves (indexes into `all`)
    shown: Vec<usize>,
    filter: String,
    filtering: bool,
    sel: usize,
    top: usize,
    form: Option<Form>,
    /// Keep the deletion target fixed while confirmation is pending.
    confirm_delete: Option<Entry>,
    /// e: this contact goes to $EDITOR (the screen is suspended for it)
    editor: Option<Entry>,
    jobs: Jobs,
    completion: thurn_core::contacts::Book,
    status: String,
    error: bool,
}

impl ContactsView {
    pub fn new(cfg: &Config, paths: &Paths, completion: thurn_core::contacts::Book) -> Self {
        let mut v = ContactsView {
            paths: paths.clone(),
            books: vec![],
            all: vec![],
            shown: vec![],
            filter: String::new(),
            filtering: false,
            sel: 0,
            top: 0,
            form: None,
            confirm_delete: None,
            editor: None,
            jobs: Jobs::new(cfg, paths),
            completion,
            status: String::new(),
            error: false,
        };
        v.reload();
        if v.books.is_empty() {
            v.say("No address books yet: turn them on in the account settings (or a contacts account), then s to sync.", false);
        }
        v
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.status = text.into();
        self.error = error;
    }

    fn reload(&mut self) {
        match Store::open(&self.paths).and_then(|s| {
            let books = addressbook::books(&s, self.jobs.config())?;
            let entries = addressbook::entries(&s, &books)?;
            Ok((books, entries))
        }) {
            Ok((b, mut e)) => {
                e.sort_by_key(|x| x.card.name().to_lowercase());
                self.books = b;
                self.all = e;
            }
            Err(e) => self.say(format!("{e:#}"), true),
        }
        self.refilter();
    }

    fn refilter(&mut self) {
        let q = self.filter.to_lowercase();
        self.shown = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                q.is_empty()
                    || e.card.name().to_lowercase().contains(&q)
                    || e.card.org().to_lowercase().contains(&q)
                    || e.card.emails().iter().any(|x| x.1.to_lowercase().contains(&q))
                    || e.card.phones().iter().any(|x| x.1.contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        self.sel = self.sel.min(self.shown.len().saturating_sub(1));
    }

    fn current(&self) -> Option<&Entry> {
        self.shown.get(self.sel).map(|&i| &self.all[i])
    }

    fn book_of(&self, e: &Entry) -> Option<Book> {
        self.books.iter().find(|b| b.id == e.book).cloned()
    }

    /// Run after earlier queued actions finish.
    fn run(&mut self, what: &str, f: impl FnOnce(Config, Paths) -> anyhow::Result<String> + Send + 'static) {
        let completion = self.completion.clone();
        let text = self.jobs.run(what, move |cfg, paths| {
            let result = f(cfg, paths.clone())?;
            completion.reload(&paths);
            Ok(result)
        });
        self.say(text, false);
    }

    /// Collect background results during the event loop.
    pub fn tick(&mut self) {
        if let Some((text, error)) = self.jobs.poll() {
            self.say(text, error);
            self.reload();
        }
    }

    /// Transfer pending work to the reader when the screen closes.
    pub fn into_jobs(self) -> Option<Jobs> {
        self.jobs.busy().then_some(self.jobs)
    }

    /// Prepare contact text for the external editor. Pass the returned text to `edited`.
    pub fn take_editor(&mut self) -> Option<Entry> {
        self.editor.take()
    }

    pub fn edited(&mut self, e: Entry, text: anyhow::Result<String>) {
        let text = match text {
            Ok(t) => t,
            Err(err) => return self.say(format!("{err:#}"), true),
        };
        let Some(card) = vcard::parse(&text) else { return self.say("that isn't a vCard any more; nothing saved", true) };
        if card == e.card {
            return self.say("no change", false);
        }
        let Some(book) = self.book_of(&e) else { return self.say("its address book is gone; sync first", true) };
        self.run("Saving", move |cfg, paths| {
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, &paths, &book, Some(&e), &card))?;
            Ok(format!("saved {}", card.name()))
        });
    }

    pub fn key(&mut self, k: KeyEvent) -> Outcome {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.form.is_some() {
            self.form_key(k);
            return Outcome::Stay;
        }
        if let Some(e) = self.confirm_delete.take() {
            if matches!(k.code, KeyCode::Char('y')) {
                let Some(book) = self.book_of(&e) else { return Outcome::Stay };
                self.run("Deleting", move |cfg, paths| {
                    block_on(addressbook::delete(&cfg.pim_account(&book.account)?, &paths, &e))?;
                    Ok(format!("deleted {}", e.card.name()))
                });
            } else {
                self.say("kept", false);
            }
            return Outcome::Stay;
        }
        if self.filtering {
            match k.code {
                KeyCode::Esc => {
                    self.filtering = false;
                    self.filter.clear();
                    self.refilter();
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.refilter();
                }
                KeyCode::Char('u') if ctrl => {
                    self.filter.clear();
                    self.refilter();
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.sel = 0;
                    self.refilter();
                }
                KeyCode::Down => self.sel = (self.sel + 1).min(self.shown.len().saturating_sub(1)),
                KeyCode::Up => self.sel = self.sel.saturating_sub(1),
                _ => {}
            }
            return Outcome::Stay;
        }
        let n = self.shown.len();
        match k.code {
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('P') => return Outcome::Close,
            KeyCode::Char('j') | KeyCode::Down => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => self.sel = self.sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.sel = n.saturating_sub(1),
            KeyCode::PageDown => self.sel = (self.sel + 20).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(20),
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('s') => {
                self.run("Syncing the address books", |cfg, paths| {
                    // Report per-account errors and continue loading the others.
                    let (n, failed) = sync_each(addressbook::accounts(&cfg), |a| a.name.clone(), |a| block_on(addressbook::sync(a, &paths)));
                    sync_result("address books", n, failed)
                });
            }
            KeyCode::Char('n') => {
                let writable = self.books.len();
                if writable == 0 {
                    self.say("no address book to add to (sync first)", true);
                } else {
                    self.form = Some(Form { fields: Default::default(), book: 0, at: 0 });
                }
            }
            KeyCode::Char('e') => self.editor = self.current().cloned(),
            KeyCode::Char('x') | KeyCode::Delete if n > 0 => self.confirm_delete = self.current().cloned(),
            KeyCode::Char('m') => {
                if let Some(e) = self.current() {
                    match e.card.emails().first() {
                        Some((_, email)) => return Outcome::Write(Addr { name: Some(e.card.name()).filter(|n| !n.is_empty()), email: email.clone() }),
                        None => self.say("no email address for them", true),
                    }
                }
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn form_key(&mut self, k: KeyEvent) {
        let nb = self.books.len().max(1);
        let Some(f) = &mut self.form else { return };
        match k.code {
            KeyCode::Esc => self.form = None,
            KeyCode::Tab | KeyCode::Down => f.at = (f.at + 1) % 4,
            KeyCode::BackTab | KeyCode::Up => f.at = (f.at + 3) % 4,
            KeyCode::Left if f.at == 3 => f.book = (f.book + nb - 1) % nb,
            KeyCode::Right | KeyCode::Char(' ') if f.at == 3 => f.book = (f.book + 1) % nb,
            KeyCode::Backspace if f.at < 3 => {
                f.fields[f.at].pop();
            }
            KeyCode::Char(c) if f.at < 3 => f.fields[f.at].push(c),
            KeyCode::Enter => {
                let name = f.fields[0].trim().to_string();
                let (email, phone) = (f.fields[1].trim().to_string(), f.fields[2].trim().to_string());
                if name.is_empty() && email.is_empty() {
                    return self.say("give a name or an address", true);
                }
                if !email.is_empty() && !email.contains('@') {
                    return self.say(format!("{email}: not an email address"), true);
                }
                let Some(book) = self.books.get(f.book).cloned() else { return };
                self.form = None;
                let shown = if name.is_empty() { email.clone() } else { name.clone() };
                let mut card = Card::new(&addressbook::new_uid(), &shown);
                if !email.is_empty() {
                    card.set_list("EMAIL", &[(vec![], email)]);
                }
                if !phone.is_empty() {
                    card.set_list("TEL", &[(vec![], phone)]);
                }
                self.filter.clear();
                self.run("Adding", move |cfg, paths| {
                    block_on(addressbook::save(&cfg.pim_account(&book.account)?, &paths, &book, None, &card))?;
                    Ok(format!("added {shown} to {}", book.name))
                });
            }
            _ => {}
        }
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect) {
        f.render_widget(Clear, area);
        let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Min(0), Constraint::Length(2)]).areas(area);
        let busy = if self.jobs.busy() { "  (working…)" } else { "" };
        let count = if self.filter.is_empty() { format!("{} contacts", self.all.len()) } else { format!("{} of {} match “{}”", self.shown.len(), self.all.len(), self.filter) };
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(" Contacts — ", Style::new().add_modifier(Modifier::BOLD)), Span::raw(count), Span::raw(busy)])),
            head,
        );
        let [left, right] = Layout::horizontal([Constraint::Percentage(40), Constraint::Min(0)]).areas(body);
        let h = left.height.saturating_sub(2) as usize;
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + h {
            self.top = self.sel + 1 - h;
        }
        let w = left.width.saturating_sub(2) as usize;
        let lines: Vec<Line> = self
            .shown
            .iter()
            .enumerate()
            .skip(self.top)
            .take(h)
            .map(|(i, &ix)| {
                let c = &self.all[ix].card;
                let email = c.emails().first().map(|e| e.1.clone()).unwrap_or_default();
                let mark = if c.is_group() { "👥 " } else { "" };
                let text = format!(" {mark}{}  {email}", c.name());
                let text: String = text.chars().take(w).collect();
                if i == self.sel { Line::styled(text, Style::new().add_modifier(Modifier::REVERSED)) } else { Line::raw(text) }
            })
            .collect();
        f.render_widget(Paragraph::new(lines).block(Block::new().borders(Borders::ALL)), left);
        let detail: Vec<Line> = match self.current() {
            Some(e) => {
                let book = self.book_of(e).map(|b| format!("{} ({})", b.name, b.account)).unwrap_or_default();
                let name = e.card.name();
                let mut v: Vec<Line> = crate::contacts_cli::describe(&e.card)
                    .lines()
                    .filter_map(|l| match l.strip_prefix("  name: ") {
                        // Omit structured name fields when they duplicate the display name.
                        Some(parts) => {
                            let words = parts.split('|').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
                            (words != name).then(|| format!("  name: {words}"))
                        }
                        None => Some(l.to_string()),
                    })
                    .map(Line::raw)
                    .collect();
                if let Some(first) = v.first_mut() {
                    *first = Line::styled(first.to_string(), Style::new().add_modifier(Modifier::BOLD));
                }
                v.push(Line::raw(""));
                v.push(Line::styled(format!("  in {book}"), Style::new().fg(Color::DarkGray)));
                v
            }
            None => vec![Line::styled(" Nobody here.", Style::new().fg(Color::DarkGray))],
        };
        f.render_widget(Paragraph::new(detail).block(Block::new().borders(Borders::ALL)).wrap(Wrap { trim: false }), right);
        let keys = if self.filtering {
            format!(" Find: {}▏  (Enter keeps it, Esc clears)", self.filter)
        } else {
            " j k move  / find  m write to  n new  e edit ($EDITOR)  x delete  s sync  Esc back".to_string()
        };
        let st = Style::new().fg(if self.error { Color::Red } else { Color::Gray });
        let status = match &self.confirm_delete {
            Some(e) => format!("Delete {}? y / n", e.card.name()),
            None => self.status.clone(),
        };
        f.render_widget(Paragraph::new(vec![Line::styled(status, st), Line::styled(keys, Style::new().fg(Color::DarkGray))]), foot);
        if let Some(form) = &self.form {
            let mut lines = vec![];
            let st = |i: usize| if form.at == i { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            for (i, label) in LABELS.iter().enumerate() {
                let cursor = if form.at == i { "▏" } else { "" };
                lines.push(Line::from(vec![Span::styled(format!("{label:>13}  "), Style::new().fg(Color::DarkGray)), Span::styled(format!("{}{cursor}", form.fields[i]), st(i))]));
            }
            let book = self.books.get(form.book).map(|b| format!("◂ {} ({}) ▸", b.name, b.account)).unwrap_or_default();
            lines.push(Line::from(vec![Span::styled(format!("{:>13}  ", "Address book"), Style::new().fg(Color::DarkGray)), Span::styled(book, st(3))]));
            lines.push(Line::raw(""));
            lines.push(Line::styled("Tab next  Enter add  Esc cancel  (more fields: e edits the whole card)", Style::new().fg(Color::DarkGray)));
            let w = 72.min(area.width.saturating_sub(2));
            let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + area.height.saturating_sub(10) / 2, width: w, height: 8.min(area.height) };
            f.render_widget(Clear, r);
            f.render_widget(Paragraph::new(lines).block(Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(" New Contact ")), r);
        }
    }
}
