use super::*;

type CheckedShares = Result<(Vec<thurn_mail::sharing::Pending>, String)>;

pub(super) struct SharedForward {
    pub draft: thurn_mail::compose::Draft,
    pub original: thurn_mail::compose::OriginalMessage,
    pub rx: mpsc::Receiver<CheckedShares>,
    pub result: Option<CheckedShares>,
}

pub(super) enum Overlay {
    SharedForward(Box<SharedForward>),
    Move { account: String, folders: Vec<String>, filter: String, sel: usize },
    Attach { id: i64, items: Vec<thurn_store::attachments::Attachment>, sel: usize },
    Links { items: Vec<thurn_render::Link>, sel: usize },
    Help,
    /// Permanent deletion requires confirmation when the message is already in Trash.
    ConfirmAttachment { raw: Vec<u8>, index: usize, name: String, open: bool },
    ConfirmDelete { row: Row, forever: bool },
}

pub(super) fn attachment_position(
    previous: &[thurn_store::attachments::Attachment],
    selected: usize,
    updated: &[thurn_store::attachments::Attachment],
) -> Option<usize> {
    let item = previous.get(selected)?;
    let same = |a: &thurn_store::attachments::Attachment, b: &thurn_store::attachments::Attachment| {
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

impl App {
    /// A double click activates the selected item. Clicking outside the popup dismisses it.
    pub(super) fn popup_mouse(&mut self, m: MouseEvent, double: bool) -> Result<()> {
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
}

impl App {
    /// Hide the selected message immediately while the engine updates its server folder.
    pub(super) fn act(&mut self, target: thurn_mail::actions::Target) {
        let Some(row) = self.cur().cloned() else { return };
        self.act_on(&row, target);
    }

    pub(super) fn act_on(&mut self, row: &Row, target: thurn_mail::actions::Target) {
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

    pub(super) fn confirm_delete(&mut self) {
        let Some(row) = self.cur() else { return };
        let forever = self.folders.iter().any(|f| f.id == row.folder_id && f.special.as_deref() == Some("trash"));
        self.overlay = Some(Overlay::ConfirmDelete { row: row.clone(), forever });
    }

    pub(super) fn open_move(&mut self) {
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

    pub(super) fn open_attachments(&mut self) -> Result<()> {
        let Some(row) = self.cur().cloned() else { return Ok(()) };
        let Some(raw) = self.store.load_body(row.id)? else {
            if let Some(acct) = self.account_of(row.folder_id) {
                self.engine.send(&acct, Cmd::FetchBody(row.id));
            }
            self.status = "message is still downloading — try again in a moment".into();
            return Ok(());
        };
        let items = thurn_store::attachments::list(&raw);
        if items.is_empty() {
            self.status = "no attachments".into();
        } else {
            self.overlay = Some(Overlay::Attach { id: row.id, items, sel: 0 });
        }
        Ok(())
    }

    pub(super) fn use_attachment(&mut self, raw: Vec<u8>, index: usize, name: &str, open: bool, confirmed: bool) -> Result<Option<Overlay>> {
        use thurn_mail::filters;
        use thurn_store::attachments;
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
    pub(super) fn overlay_key(&mut self, ov: Overlay, k: KeyEvent) -> Result<Option<Overlay>> {
        use thurn_store::attachments;
        Ok(match ov {
            Overlay::Help => None,
            Overlay::SharedForward(mut share) => {
                match k.code {
                    KeyCode::Char(key @ ('i' | 'r')) if matches!(share.result, Some(Ok(_))) => {
                        if let Some(Ok((files, _))) = share.result { share.draft.shared = files; }
                        if key == 'r' { for file in &mut share.draft.shared { file.set_renew(true); } }
                    }
                    KeyCode::Char('w') => {}
                    KeyCode::Esc => return Ok(None),
                    _ => return Ok(Some(Overlay::SharedForward(share))),
                }
                self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, share.draft, Some(share.original), None, self.contacts.clone()));
                None
            }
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
                        self.act_on(&row, thurn_mail::actions::Target::Trash);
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
                            self.act(thurn_mail::actions::Target::Folder(name));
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
                    || (self.cfg.filters.virus != thurn_app::config::ClamMode::Off && items.iter().any(|a| a.on_server))) {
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
}

impl App {
    pub(super) fn draw_overlay(&mut self, f: &mut Frame) {
        if let Some(Overlay::SharedForward(share)) = &mut self.overlay && share.result.is_none() {
            share.result = match share.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("Storage check stopped"))),
                Err(mpsc::TryRecvError::Empty) => None,
            };
        }
        let Some(ov) = &self.overlay else { return };
        let first_item = match ov {
            Overlay::Move { .. } => 3,
            _ => 1,
        };
        let (title, lines): (String, Vec<Line>) = match ov {
            Overlay::SharedForward(share) => {
                let mut lines = vec![Line::raw(" w  forward without shared files      Esc  cancel")];
                match &share.result {
                    Some(Ok((_, summary))) => {
                        lines.push(Line::raw(" i  reuse active links     r  renew all and invalidate old links"));
                        lines.push(Line::raw(" Both create new links for expired or revoked files when sent."));
                        lines.extend(summary.lines().map(|s| Line::raw(thurn_base::terminal_text(s, false))));
                    }
                    Some(Err(e)) => lines.push(Line::raw(thurn_base::terminal_text(&format!("{e:#}"), false).into_owned())),
                    None => lines.push(Line::raw(" Checking shared files…")),
                }
                (" Forward shared files? ".into(), lines)
            }
            Overlay::Help => (" Keys (any key closes) ".into(), HELP.lines().map(|l| Line::raw(l.to_string())).collect()),
            Overlay::ConfirmAttachment { name, open, .. } => (
                format!(" {} {name}? ", if *open { "Open" } else { "Save" }),
                vec![Line::raw(thurn_mail::filters::UNSCANNED_WARNING), Line::raw(" y  continue      any other key  cancel")],
            ),
            Overlay::ConfirmDelete { row, forever } => (
                if *forever { " Delete permanently? ".into() } else { " Delete? ".into() },
                vec![
                    Line::raw(format!(" {}", thurn_base::terminal_text(&row.subject, false))),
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
                        let restriction = if thurn_store::attachments::save_only(&a.name, &a.content_type) { "  save only" } else { "" };
                        Line::styled(format!(" {:<40} {:<28} {:>7} KB{note}{restriction}", fit(&a.name, 40), fit(&a.content_type, 28), a.size.div_ceil(1024)), style)
                    })
                    .collect();
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    format!(" Enter/s save to {}   o open   Esc close", thurn_store::attachments::download_dir().display()),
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
}

#[cfg(test)]
mod attachment_selection_tests {
    use super::*;
    use thurn_store::attachments::Attachment;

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
