//! Terminal message editor with identity selection, recipient fields, attachments, and
//! security options. Alt-E opens the draft in $EDITOR.

use thurn_core::compose::{Addr, Draft, OriginalMessage, ReplyKind, parse_addrs};
use thurn_core::config::Config;
use thurn_core::contacts::{Book, Contact};
use thurn_core::crypto::Protocol;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

pub enum Outcome {
    Nothing,
    Send(Box<Draft>),
    /// Send another copy after the unconfirmed-delivery review.
    Resend(Box<Draft>),
    Postpone(Box<Draft>),
    Cancel,
    /// Edit the draft in $EDITOR (the TUI suspends the screen).
    External,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    Button(usize),
    From,
    To,
    Cc,
    Bcc,
    Subject,
    Security,
    Attach,
    Body,
}

const LABEL_W: u16 = 10;

#[derive(Clone, Copy, PartialEq)]
enum Button {
    Send,
    Draft,
    Cancel,
    Toggle,
}

pub struct ComposeView {
    draft: Draft,
    /// Preserve the source account and message for switching reply modes.
    original: Option<OriginalMessage>,
    kind: Option<ReplyKind>,
    title: String,
    identities: Vec<(String, Addr)>,
    to: TextArea<'static>,
    cc: TextArea<'static>,
    bcc: TextArea<'static>,
    subject: TextArea<'static>,
    body: TextArea<'static>,
    adding: Option<TextArea<'static>>,
    focus: Field,
    buttons: Vec<Button>,
    /// Widget bounds used for mouse input.
    hits: Vec<(Rect, Field)>,
    body_area: Rect,
    /// Use address-book entries and prior recipients for completion.
    contacts: Book,
    /// Track the selected completion and its screen position for mouse input.
    suggest: Vec<Contact>,
    pick: usize,
    suggest_hits: Vec<Rect>,
    confirm_discard: bool,
    confirm_resend: bool,
    message: Option<(String, bool)>,
    pristine: String,
}

fn body_field(text: &str) -> TextArea<'static> {
    let mut body = TextArea::new(text.lines().map(str::to_string).collect());
    body.set_wrap_mode(WrapMode::WordOrGlyph);
    body.set_cursor_line_style(Style::new());
    body
}

fn line_field(text: &str) -> TextArea<'static> {
    let mut t = TextArea::new(vec![text.to_string()]);
    t.set_cursor_line_style(Style::new());
    t.move_cursor(CursorMove::End);
    t
}

fn list(v: &[Addr]) -> String {
    v.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ")
}

impl ComposeView {
    pub fn new(cfg: &Config, draft: Draft, original: Option<OriginalMessage>, kind: Option<ReplyKind>, contacts: Book) -> Self {
        let title = match (kind, &original) {
            (Some(ReplyKind::All), _) => "Reply all",
            (Some(ReplyKind::List), _) => "Reply to list",
            (Some(ReplyKind::Sender), _) => "Reply",
            (None, Some(_)) => "Forward",
            (None, None) => "New message",
        }
        .to_string();
        let identities = thurn_core::compose::sender_identities(cfg, &draft);
        let body = body_field(&draft.body);
        let mut buttons = vec![Button::Send, Button::Draft, Button::Cancel];
        if kind.is_some() {
            buttons.push(Button::Toggle);
        }
        let mut v = Self {
            to: line_field(&list(&draft.to)),
            cc: line_field(&list(&draft.cc)),
            bcc: line_field(&list(&draft.bcc)),
            subject: line_field(&draft.subject),
            body,
            draft,
            original,
            kind,
            title,
            identities,
            adding: None,
            focus: if kind.is_some() { Field::Body } else { Field::To },
            buttons,
            hits: vec![],
            body_area: Rect::default(),
            confirm_discard: false,
            confirm_resend: false,
            message: None,
            pristine: String::new(),
            contacts,
            suggest: vec![],
            pick: 0,
            suggest_hits: vec![],
        };
        v.pristine = v.snapshot();
        v
    }

    fn snapshot(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{:?}\n{:?}",
            self.draft.from,
            self.to.lines().join(""),
            self.cc.lines().join(""),
            self.bcc.lines().join(""),
            self.subject.lines().join(""),
            self.body.lines().join("\n"),
            self.draft.security,
            (&self.draft.attachments, &self.draft.shared, &self.draft.unresolved, self.draft.send_at)
        )
    }

    fn modified(&self) -> bool {
        self.snapshot() != self.pristine
    }

    pub fn draft(&self) -> Draft {
        let mut d = self.draft.clone();
        d.to = parse_addrs(&self.to.lines().join(" "));
        d.cc = parse_addrs(&self.cc.lines().join(" "));
        d.bcc = parse_addrs(&self.bcc.lines().join(" "));
        d.subject = self.subject.lines().join(" ").trim().to_string();
        let mut body = self.body.lines().join("\n");
        if !body.ends_with('\n') {
            body.push('\n');
        }
        d.body = body;
        let recipients = d.recipients();
        thurn_core::crypto::resolve(&mut d.security, &recipients);
        d
    }

    /// Reload the draft after the external editor exits.
    pub fn reload(&mut self, d: Draft) {
        self.to = line_field(&list(&d.to));
        self.cc = line_field(&list(&d.cc));
        self.bcc = line_field(&list(&d.bcc));
        self.subject = line_field(&d.subject);
        self.body = body_field(&d.body);
        self.draft = d;
        if self.identity_index().is_none() {
            self.identities.insert(0, (self.draft.account.clone(), self.draft.from.clone()));
        }
    }

    fn identity_index(&self) -> Option<usize> {
        let d = &self.draft;
        self.identities.iter().position(|(acct, a)| *acct == d.account && a.email.eq_ignore_ascii_case(&d.from.email))
    }

    /// Complete only the fragment following the last comma.
    fn typed(&self) -> Option<String> {
        let t = match self.focus {
            Field::To => &self.to,
            Field::Cc => &self.cc,
            Field::Bcc => &self.bcc,
            _ => return None,
        };
        let line = t.lines().join("");
        let token = line.rsplit(',').next().unwrap_or("").trim().to_string();
        // A complete display-name address needs no completion.
        (!token.contains('<') && !token.is_empty()).then_some(token)
    }

    fn update_suggestions(&mut self) {
        self.suggest = match self.typed() {
            Some(t) => {
                let found: Vec<Contact> = self.contacts.query(&t, 8).unwrap_or_else(|e| { log::warn!("address completion: {e:#}"); vec![] });
                if found.len() == 1 && found[0].email.eq_ignore_ascii_case(&t) { vec![] } else { found }
            }
            None => vec![],
        };
        self.pick = self.pick.min(self.suggest.len().saturating_sub(1));
    }

    /// Replace the current address fragment and advance to the next recipient.
    fn accept(&mut self, i: usize) {
        let Some(c) = self.suggest.get(i).cloned() else { return };
        let f = self.focus;
        let Some(t) = self.text_field(f) else { return };
        let line = t.lines().join("");
        let keep = match line.rfind(',') {
            Some(at) => format!("{}, ", line[..at].trim_end()),
            None => String::new(),
        };
        *t = line_field(&format!("{keep}{}, ", c.insert_text()));
        self.suggest.clear();
        self.pick = 0;
    }

    pub fn say(&mut self, msg: impl Into<String>, error: bool) {
        self.message = Some((msg.into(), error));
    }

    pub fn review_resend(&mut self) {
        self.confirm_resend = true;
    }

    fn order(&self) -> Vec<Field> {
        let mut v: Vec<Field> = (0..self.buttons.len()).map(Field::Button).collect();
        v.extend([Field::From, Field::To, Field::Cc, Field::Bcc, Field::Subject, Field::Security, Field::Attach, Field::Body]);
        v
    }

    fn step(&mut self, by: i32) {
        self.suggest.clear();
        let order = self.order();
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0) as i32;
        let n = order.len() as i32;
        self.focus = order[((i + by).rem_euclid(n)) as usize];
        if matches!(self.focus, Field::To | Field::Cc | Field::Bcc) {
            // Recompute automatic encryption after recipient edits.
            let d = self.draft();
            self.draft.security = d.security;
        }
    }

    fn text_field(&mut self, f: Field) -> Option<&mut TextArea<'static>> {
        match f {
            Field::To => Some(&mut self.to),
            Field::Cc => Some(&mut self.cc),
            Field::Bcc => Some(&mut self.bcc),
            Field::Subject => Some(&mut self.subject),
            Field::Body => Some(&mut self.body),
            _ => None,
        }
    }

    fn press(&mut self, cfg: &Config, b: Button) -> Outcome {
        match b {
            Button::Send => Outcome::Send(Box::new(self.draft())),
            Button::Draft => Outcome::Postpone(Box::new(self.draft())),
            Button::Cancel => {
                if self.modified() {
                    self.confirm_discard = true;
                    Outcome::Nothing
                } else {
                    Outcome::Cancel
                }
            }
            Button::Toggle => {
                self.toggle_with(cfg);
                Outcome::Nothing
            }
        }
    }

    /// Switching reply modes updates To and Cc while preserving the user's other edits.
    pub fn toggle_with(&mut self, cfg: &Config) {
        let (Some(kind), Some(original)) = (self.kind, &self.original) else { return };
        let other = if kind == ReplyKind::All { ReplyKind::Sender } else { ReplyKind::All };
        match Draft::reply(cfg, &original.account, original.folder_role.as_deref(), &original.raw, other) {
            Ok(d) => {
                self.to = line_field(&list(&d.to));
                self.cc = line_field(&list(&d.cc));
                self.kind = Some(other);
                self.title = if other == ReplyKind::All { "Reply all" } else { "Reply" }.into();
                self.say(if other == ReplyKind::All { "replying to everyone" } else { "replying to the sender only" }, false);
            }
            Err(e) => self.say(format!("{e:#}"), true),
        }
    }

    fn cycle_security(&mut self) {
        self.draft.security.cycle();
        self.draft.message_security = true;
    }

    fn cycle_from(&mut self, cfg: &Config, by: i32) {
        let n = self.identities.len() as i32;
        if n < 2 {
            return;
        }
        let i = self.identity_index().unwrap_or(0) as i32;
        let (account, addr) = self.identities[((i + by).rem_euclid(n)) as usize].clone();
        let body = self.body.lines().join("\n");
        self.draft.body = body.clone();
        self.draft.set_sender(cfg, account, addr);
        if self.draft.body != body {
            let at = self.body.cursor();
            self.body = body_field(&self.draft.body);
            self.body.move_cursor(CursorMove::Jump(at.0 as u16, at.1 as u16));
        }
    }

    pub fn key(&mut self, cfg: &Config, k: KeyEvent) -> Outcome {
        self.message = None;
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if self.confirm_discard {
            self.confirm_discard = false;
            return if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) { Outcome::Cancel } else { Outcome::Nothing };
        }
        if std::mem::take(&mut self.confirm_resend) {
            return if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) { Outcome::Resend(Box::new(self.draft())) } else { Outcome::Nothing };
        }
        if let Some(input) = &mut self.adding {
            match k.code {
                KeyCode::Esc => self.adding = None,
                KeyCode::Enter => {
                    let p = input.lines().join("").trim().to_string();
                    self.adding = None;
                    if !p.is_empty() {
                        let path = if let Some(rest) = p.strip_prefix("~/") {
                            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(rest)).unwrap_or_else(|| p.clone().into())
                        } else {
                            p.clone().into()
                        };
                        if path.is_file() {
                            // Choosing a file the saved draft listed resolves that entry.
                            self.draft.unresolved.retain(|u| u != &path);
                            self.draft.attachments.push(path);
                        } else {
                            self.say(format!("not a file: {p}"), true);
                        }
                    }
                }
                _ => {
                    input.input(k);
                }
            }
            return Outcome::Nothing;
        }
        if !self.suggest.is_empty() {
            match k.code {
                KeyCode::Down => {
                    self.pick = (self.pick + 1).min(self.suggest.len() - 1);
                    return Outcome::Nothing;
                }
                KeyCode::Up => {
                    self.pick = self.pick.saturating_sub(1);
                    return Outcome::Nothing;
                }
                KeyCode::Tab | KeyCode::Enter => {
                    self.accept(self.pick);
                    return Outcome::Nothing;
                }
                KeyCode::Esc => {
                    self.suggest.clear();
                    return Outcome::Nothing;
                }
                _ => {}
            }
        }
        match k.code {
            KeyCode::Char('s') if alt => return self.press(cfg, Button::Send),
            KeyCode::Char('d') if alt => return self.press(cfg, Button::Draft),
            KeyCode::Char('r') if alt && self.kind.is_some() => {
                self.toggle_with(cfg);
                return Outcome::Nothing;
            }
            KeyCode::Char('e') if alt => return Outcome::External,
            KeyCode::Esc => return self.press(cfg, Button::Cancel),
            KeyCode::Tab => {
                self.step(1);
                return Outcome::Nothing;
            }
            KeyCode::BackTab => {
                self.step(-1);
                return Outcome::Nothing;
            }
            _ => {}
        }
        match self.focus {
            Field::Button(i) => match k.code {
                KeyCode::Enter | KeyCode::Char(' ') => return self.press(cfg, self.buttons[i]),
                KeyCode::Left => self.focus = Field::Button(i.saturating_sub(1)),
                KeyCode::Right => self.focus = Field::Button((i + 1).min(self.buttons.len() - 1)),
                KeyCode::Down => self.focus = Field::From,
                _ => {}
            },
            Field::From => match k.code {
                KeyCode::Left => self.cycle_from(cfg, -1),
                KeyCode::Right | KeyCode::Char(' ') | KeyCode::Enter => self.cycle_from(cfg, 1),
                KeyCode::Up => self.step(-1),
                KeyCode::Down => self.step(1),
                _ => {}
            },
            Field::Security => match k.code {
                KeyCode::Char(' ') | KeyCode::Enter => self.cycle_security(),
                KeyCode::Left | KeyCode::Right => {
                    let p = if self.draft.security.protocol == Protocol::Pgp { Protocol::Smime } else { Protocol::Pgp };
                    self.draft.security.protocol = p;
                    let id = cfg.account(&self.draft.account).ok().and_then(|a| a.identity(&self.draft.from.email));
                    self.draft.security.key = id.and_then(|i| i.key_for(p));
                    self.draft.message_security = true;
                }
                KeyCode::Up => self.step(-1),
                KeyCode::Down => self.step(1),
                _ => {}
            },
            Field::Attach => match k.code {
                KeyCode::Enter | KeyCode::Char('a') => {
                    let mut t = line_field("");
                    t.set_placeholder_text("path of the file to attach (Enter adds, Esc cancels)");
                    self.adding = Some(t);
                }
                KeyCode::Backspace | KeyCode::Delete => {
                    if self.draft.attachments.pop().is_none() && self.draft.unresolved.pop().is_none() && self.draft.shared.pop().is_none() {
                        self.draft.carried.pop();
                    }
                }
                KeyCode::Up => self.step(-1),
                KeyCode::Down => self.step(1),
                _ => {}
            },
            f @ (Field::To | Field::Cc | Field::Bcc | Field::Subject) => match k.code {
                KeyCode::Enter | KeyCode::Down => self.step(1),
                KeyCode::Up => self.step(-1),
                _ => {
                    if let Some(t) = self.text_field(f) {
                        t.input(k);
                    }
                    self.update_suggestions();
                }
            },
            Field::Body => {
                self.body.input(k);
            }
        }
        Outcome::Nothing
    }

    pub fn mouse(&mut self, cfg: &Config, m: MouseEvent) -> Outcome {
        let inside = |r: Rect| m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.confirm_discard || self.confirm_resend {
                    return Outcome::Nothing;
                }
                if let Some(i) = self.suggest_hits.iter().position(|r| inside(*r)) {
                    self.accept(i);
                    return Outcome::Nothing;
                }
                self.suggest.clear();
                let Some(&(r, f)) = self.hits.iter().find(|(r, _)| inside(*r)) else { return Outcome::Nothing };
                self.focus = f;
                match f {
                    Field::Button(i) => return self.press(cfg, self.buttons[i]),
                    Field::From => self.cycle_from(cfg, 1),
                    Field::Security => self.cycle_security(),
                    Field::Body => {
                        let (top, left) = self.body.scroll_offset();
                        let row = (m.row - r.y) as usize + top as usize;
                        let col = (m.column - r.x) as usize + left as usize;
                        let c = self.body.screen_to_data(row, col);
                        self.body.move_cursor(CursorMove::Jump(c.0 as u16, c.1 as u16));
                    }
                    _ => {}
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if inside(self.body_area) => {
                let down = m.kind == MouseEventKind::ScrollDown;
                for _ in 0..3 {
                    self.body.move_cursor(if down { CursorMove::Down } else { CursorMove::Up });
                }
            }
            _ => {}
        }
        Outcome::Nothing
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect) {
        self.hits.clear();
        let account = &self.draft.account;
        let block = Block::new()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Cyan))
            .title(format!(" {} — {account} ", self.title));
        let inner = block.inner(area);
        f.render_widget(Clear, area);
        f.render_widget(block, area);
        let w = inner.width;
        let row = |i: u16| Rect { x: inner.x, y: inner.y + i, width: w, height: 1 };
        let focus_style = Style::new().add_modifier(Modifier::REVERSED);

        let mut x = inner.x + 1;
        for (i, b) in self.buttons.iter().enumerate() {
            let label = match b {
                Button::Send => " Send  Alt-S ".to_string(),
                Button::Draft => " Save draft  Alt-D ".to_string(),
                Button::Cancel => " Cancel  Esc ".to_string(),
                Button::Toggle => {
                    if self.kind == Some(ReplyKind::All) { " ⇄ Reply to sender only  Alt-R ".into() } else { " ⇄ Reply all  Alt-R ".into() }
                }
            };
            let width = unicode_width::UnicodeWidthStr::width(label.as_str()) as u16 + 2;
            let r = Rect { x, y: inner.y, width: width.min((inner.x + w).saturating_sub(x)), height: 1 };
            let style = match (self.focus == Field::Button(i), b) {
                (true, _) => focus_style,
                (false, Button::Send) => Style::new().fg(Color::Black).bg(Color::Green),
                (false, _) => Style::new().fg(Color::Black).bg(Color::Gray),
            };
            f.render_widget(Paragraph::new(Line::styled(format!("[{label}]"), style)), r);
            self.hits.push((r, Field::Button(i)));
            x += width + 2;
        }

        let label = |name: &str, field: Field, focus: Field| {
            let st = if field == focus { Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { Style::new().fg(Color::DarkGray) };
            Span::styled(format!("{name:<width$}", width = LABEL_W as usize), st)
        };
        let value_rect = |r: Rect| Rect { x: r.x + LABEL_W, width: r.width.saturating_sub(LABEL_W), ..r };

        let r = row(2);
        let from_hint = if self.identities.len() > 1 { "   ◂ ▸ other identity" } else { "" };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                label("From:", Field::From, self.focus),
                Span::styled(self.draft.from.to_string(), if self.focus == Field::From { focus_style } else { Style::new() }),
                Span::styled(from_hint, Style::new().fg(Color::DarkGray)),
            ])),
            r,
        );
        self.hits.push((r, Field::From));

        let focus = self.focus;
        for (i, (name, field)) in [("To:", Field::To), ("Cc:", Field::Cc), ("Bcc:", Field::Bcc), ("Subject:", Field::Subject)]
            .into_iter()
            .enumerate()
        {
            let r = row(3 + i as u16);
            f.render_widget(Paragraph::new(Line::from(label(name, field, focus))), r);
            let t = self.text_field(field).unwrap();
            t.set_cursor_style(if field == focus { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() });
            f.render_widget(&*t, value_rect(r));
            self.hits.push((r, field));
        }

        let r = row(7);
        let sec = &self.draft.security;
        let what = match (sec.sign, sec.encrypt) {
            (false, false) if sec.auto => "encrypt when every recipient has a key (none has one now)".to_string(),
            (false, false) => "none".to_string(),
            (true, false) => format!("signed ({})", sec.protocol.label()),
            (false, true) => format!("encrypted ({})", sec.protocol.label()),
            (true, true) => format!("signed and encrypted ({})", sec.protocol.label()),
        };
        let hint = if self.focus == Field::Security { "   Space: change   ◂ ▸ OpenPGP / S/MIME" } else { "" };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                label("Security:", Field::Security, self.focus),
                Span::styled(what, if self.focus == Field::Security { focus_style } else { Style::new() }),
                Span::styled(hint, Style::new().fg(Color::DarkGray)),
            ])),
            r,
        );
        self.hits.push((r, Field::Security));

        let r = row(8);
        if let Some(input) = &mut self.adding {
            f.render_widget(Paragraph::new(Line::from(label("Attach:", Field::Attach, Field::Attach))), r);
            input.set_cursor_style(Style::new().add_modifier(Modifier::REVERSED));
            f.render_widget(&*input, value_rect(r));
        } else {
            let mut names: Vec<String> = self
                .draft
                .attachments
                .iter()
                .map(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    match std::fs::metadata(p).ok().filter(|m| m.is_file()) {
                        Some(m) => format!("{name} ({} KB)", m.len().div_ceil(1024)),
                        // Missing draft attachments must be replaced or removed before sending.
                        None => format!("{name} (missing)"),
                    }
                })
                .collect();
            // A saved draft's paths are never read; they stay missing until attached again.
            names.extend(self.draft.unresolved.iter().map(|p| {
                format!("{} (missing)", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
            }));
            names.extend(self.draft.shared.iter().map(|f| format!("{} ({})", f.name(), f.link_label())));
            names.extend(self.draft.carried.iter().map(|c| format!("{} ({} KB)", c.name, c.data.len().div_ceil(1024))));
            let shown = if names.is_empty() { "none".to_string() } else { names.join(", ") };
            let hint = if self.focus == Field::Attach { "   Enter: add a file   Backspace: remove the last" } else { "" };
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    label("Attach:", Field::Attach, self.focus),
                    Span::styled(shown, if self.focus == Field::Attach { focus_style } else { Style::new() }),
                    Span::styled(hint, Style::new().fg(Color::DarkGray)),
                ])),
                r,
            );
        }
        self.hits.push((r, Field::Attach));

        let r = row(9);
        f.render_widget(Paragraph::new(Line::styled("─".repeat(w as usize), Style::new().fg(Color::DarkGray))), r);
        let body_h = inner.height.saturating_sub(11);
        let body_r = Rect { x: inner.x, y: inner.y + 10, width: w, height: body_h };
        self.body.set_cursor_style(if self.focus == Field::Body { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() });
        f.render_widget(&self.body, body_r);
        self.body_area = body_r;
        self.hits.push((body_r, Field::Body));

        let r = row(inner.height.saturating_sub(1));
        let line = if self.confirm_discard {
            Line::styled("Discard this message? y = discard, any other key = keep writing", Style::new().fg(Color::Yellow))
        } else if self.confirm_resend {
            Line::styled("Delivery unconfirmed. Check Sent. y = another copy, other key = keep writing", Style::new().fg(Color::Yellow))
        } else if let Some((m, err)) = &self.message {
            Line::styled(m.clone(), Style::new().fg(if *err { Color::Red } else { Color::Green }))
        } else {
            Line::styled(
                "Tab / Shift-Tab: next / previous field   Alt-E: edit in $EDITOR   Ctrl-U / Ctrl-R: undo / redo",
                Style::new().fg(Color::DarkGray),
            )
        };
        f.render_widget(Paragraph::new(line), r);

        self.suggest_hits.clear();
        let field_row = match self.focus {
            Field::To => 3,
            Field::Cc => 4,
            Field::Bcc => 5,
            _ => return,
        };
        if self.suggest.is_empty() {
            return;
        }
        let w = (w.saturating_sub(LABEL_W + 2)).min(80);
        let h = self.suggest.len() as u16 + 2;
        let r = Rect { x: inner.x + LABEL_W - 1, y: inner.y + field_row + 1, width: w, height: h };
        let block = Block::new()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Cyan))
            .title(" ↑↓ choose · Tab/Enter take · Esc close ");
        let lines: Vec<Line> = self
            .suggest
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let how = match (c.sent, c.received) {
                    (0, r) => format!("  wrote to you {r}×"),
                    (s, _) => format!("  you wrote {s}×"),
                };
                let st = if i == self.pick { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
                Line::from(vec![Span::styled(c.label(), st), Span::styled(how, Style::new().fg(Color::DarkGray))])
            })
            .collect();
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(lines).block(block), r);
        for i in 0..self.suggest.len() as u16 {
            self.suggest_hits.push(Rect { x: r.x + 1, y: r.y + 1 + i, width: r.width.saturating_sub(2), height: 1 });
        }
    }
}
