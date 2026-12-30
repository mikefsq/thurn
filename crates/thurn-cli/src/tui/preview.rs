use super::*;

/// Rows a paragraph takes when wrapped to `width` (for the preview's bar).
pub(super) fn wrapped_rows(lines: &[Line], width: u16) -> usize {
    Paragraph::new(lines.to_vec()).wrap(Wrap { trim: false }).line_count(width.max(1))
}

pub(super) fn max_scroll(rows: usize, height: u16) -> u16 {
    rows.saturating_sub(height as usize).min(u16::MAX as usize) as u16
}

#[derive(Clone, Copy)]
pub(super) enum ReadTimer {
    WaitingForBody,
    Shown(Instant),
    Suppressed,
}

pub(super) struct Preview {
    pub(super) id: i64,
    /// Encrypted and needs the passphrase (D asks for it).
    pub(super) locked: bool,
    /// Signed by OpenPGP keys we don't have (K looks them up).
    pub(super) unknown_keys: Vec<String>,
    /// Rows the text takes on screen, wrapped (set when drawn).
    pub(super) rows: usize,
    pub(super) rows_width: u16,
    pub(super) links: Vec<thurn_render::Link>,
    /// Rewrap when the pane width differs from the previous layout.
    pub(super) width: u16,
    /// Decrypted for display: never written out (no browser view).
    pub(super) decrypted: bool,
    /// Text or HTML version, as chosen for this message (buttons / H).
    pub(super) choice: thurn_render::Choice,
    pub(super) html: bool,
    /// Retain the rendered row for hit testing the body selector.
    pub(super) switch_line: Option<usize>,
    pub(super) switch_row: Option<usize>,
    pub(super) lines: Vec<Line<'static>>,
    pub(super) scroll: u16,
    pub(super) read_timer: ReadTimer,
}

impl App {
    /// Show the selected message, asking the engine for the body if needed.
    pub(super) fn show_preview(&mut self, refresh: bool) -> Result<()> {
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
        let opened = raw.as_deref().map(thurn_mail::crypto::open_quiet);
        if opened.as_ref().is_some_and(|o| o.report.partial)
            && let Some(acct) = self.account_of(row.folder_id)
        {
            self.engine.send(&acct, Cmd::Complete(row.id));  // A partial message lacks the original bytes needed to verify a signature.
        }
        let shown = opened.as_ref().and_then(|o| o.display.as_deref()).or(raw.as_deref());
        let mut report = opened.as_ref().map(|o| o.report.lines()).unwrap_or_default();
        if let Some(note) = row.draft_schedule.and_then(|s| s.notice()) {
            report.insert(0, (thurn_mail::crypto::Tone::Warn, note.into()));
        }
        // Use outer headers for checks even when the displayed body was decrypted.
        let mut verified = None;
        if let Some(r) = raw.as_deref() {
            let history = self.contacts.history();
            match thurn_mail::checks::get(&self.store, &self.cfg, &history, row.id, r) {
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
            _ => thurn_app::config::view_choice(self.cfg.view.default).0,
        };
        let mime = shown.map(thurn_store::attachments::PreviewMime::for_index);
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
    pub(super) fn choose_version(&mut self, html: bool) -> Result<()> {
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
    pub(super) fn view_in_browser(&mut self) {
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
            let file = thurn_base::PrivateText::create(&self.paths, "view", "html", &page)?;
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(3600));
                if old && e.file_name().to_string_lossy().ends_with(".html") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            thurn_store::attachments::open_path(file.path())?;
            Ok(file.keep())
        })();
        match result {
            Ok(_) => (self.status, self.error) = ("Opened a local copy in your browser.".into(), false),
            Err(e) => (self.status, self.error) = (format!("{e:#}"), true),
        }
    }

    /// Put text on the clipboard through the terminal (OSC 52): no other
    /// program involved, works over ssh, supported by kitty and most others.
    pub(super) fn copy(&mut self, text: &str) {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(text);
        let mut out = std::io::stdout();
        let _ = std::io::Write::write_all(&mut out, format!("\x1b]52;c;{b64}\x07").as_bytes());
        let _ = std::io::Write::flush(&mut out);
        self.status = format!("copied: {}", fit(text, 80).trim_end());
        self.error = false;
    }

    pub(super) fn ask_unlock(&mut self) {
        match &self.preview {
            Some(p) if p.locked => self.unlock = Some(p.id),
            _ => self.status = "nothing to decrypt".into(),
        }
    }

    pub(super) fn maybe_mark_read(&mut self) {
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

    pub(super) fn toggle_flag(&mut self, flag: u8) {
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
}

impl App {
    pub(super) fn preview_key(&mut self, k: KeyEvent) -> Result<()> {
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

    pub(super) fn scroll_preview(&mut self, by: i32) {
        if let Some(p) = &mut self.preview {
            // Clamp scrolling to the final screenful after layout.
            let rows = if p.rows > 0 { p.rows } else { p.lines.len() };
            p.scroll = (p.scroll as i32).saturating_add(by).clamp(0, max_scroll(rows, self.preview_h) as i32) as u16;
        }
    }
}

impl App {
    pub(super) fn draw_preview(&mut self, f: &mut Frame, area: Rect) {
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
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    row: &Row,
    mime: Option<&thurn_store::attachments::PreviewMime<'_>>,
    security: &[(Tone, String)],
    locked: bool,
    mailbox: &str,
    shown: &thurn_render::Shown,
    verified: Option<&str>,
) -> (Vec<Line<'static>>, Option<usize>) {
    let (body, html, both) = (&shown.rendered, shown.html, shown.both);
    let label = |k: &str| Span::styled(format!("{k:<9}"), Style::new().fg(Color::DarkGray));
    // Sender-supplied header text cannot move or hide the text around it.
    let clean = |s: &str| thurn_base::terminal_text(s, false).into_owned();
    let Some(mime) = mime else {
        return (vec![
            Line::from(vec![label("From:"), Span::raw(clean(&row.sender))]),
            Line::from(vec![label("Subject:"), Span::styled(clean(&row.subject), Style::new().add_modifier(Modifier::BOLD))]),
            Line::raw(""),
            Line::styled("fetching message…", Style::new().fg(Color::DarkGray)),
        ], None);
    };
    let raw = mime.raw();
    let Some(msg) = MessageParser::default().parse(raw) else {
        return (vec![Line::raw("(unreadable message)")], None);
    };
    use thurn_render::address_list as addrs;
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
    let mut from = vec![label("From:"), Span::raw(clean(&addrs(msg.from())))];
    if let Some(v) = verified {
        let short = v.split_once(" (").map(|(_, r)| r.trim_end_matches(')')).unwrap_or(v);
        from.push(Span::styled(format!("   ✔ {short}"), Style::new().fg(Color::Green)));
    }
    lines.push(Line::from(from));
    let to = clean(&addrs(msg.to()));
    if !to.is_empty() {
        lines.push(Line::from(vec![label("To:"), Span::raw(to)]));
    }
    let cc = clean(&addrs(msg.cc()));
    if !cc.is_empty() {
        lines.push(Line::from(vec![label("Cc:"), Span::raw(cc)]));
    }
    lines.push(Line::from(vec![label("Date:"), Span::raw(fmt_date(row.date)), Span::styled(format!("   {mailbox}"), Style::new().fg(Color::DarkGray))]));
    lines.push(Line::from(vec![
        label("Subject:"),
        Span::styled(clean(msg.subject().unwrap_or("")), Style::new().add_modifier(Modifier::BOLD)),
    ]));
    for o in thurn_store::partial::omitted(raw) {
        lines.push(Line::styled(
            format!("📎 {} ({} KB)  — on the server; v to fetch", thurn_store::attachments::display_name(&o.name, &o.content_type), o.size.div_ceil(1024)),
            Style::new().fg(Color::DarkGray),
        ));
    }
    // Ciphertext cannot supply attachment metadata before decryption.
    for (a, item) in thurn_render::mime::attachments(&msg).filter(|a| !locked && !a.is_content_type("message", "external-body")).zip(mime.attachments(&msg)) {
        let name = clean(a.attachment_name().unwrap_or("(unnamed)"));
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

pub(super) const SWITCH_TEXT: &str = " Text ";
pub(super) const SWITCH_GAP: &str = " ";
pub(super) const SWITCH_HTML: &str = " HTML ";

pub(super) fn links_note(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "   L: the link".into(),
        n => format!("   L: {n} links"),
    }
}

#[test]
fn render_message_headers_and_links() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = mailbox(dir.path())?;
    let raw = b"From: a@example.org\r\nTo: b@example.org\r\nSubject: Greetings\r\n\r\nhttps://example.org/1 https://example.org/2";
    let mime = thurn_store::attachments::PreviewMime::for_index(raw);
    let mut shown = thurn_render::render_message(raw, 80, thurn_render::Choice::Text);
    shown.both = true;
    let render = |locked| render_message(&app.rows[0], Some(&mime), &[(Tone::Warn, "check sender".into())],
                                        locked, "INBOX", &shown, None);
    let (lines, at) = render(false);
    let text = lines.iter().map(Line::to_string).collect::<Vec<_>>();
    for (line, label) in text.iter().zip(["! check sender", "From:", "To:", "Date:", "Subject:"]) {
        assert!(line.starts_with(label), "{line}");
    }
    assert!(text[4].contains("Greetings"));
    assert!(text[at.unwrap()].contains(&links_note(2)));
    let (lines, at) = render(true);
    assert_eq!(at, None);
    assert!(lines.iter().any(|l| l.to_string() == "(encrypted)"));
    Ok(())
}
