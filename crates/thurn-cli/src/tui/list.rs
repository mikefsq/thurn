use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Focus {
    Folders,
    List,
    Preview,
}

/// Message list columns (keys 1-4, or click the header).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Col {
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

pub(super) type Sort = Option<(Col, bool)>;

/// One line of the message list (threads may fold into one line).
#[derive(Clone)]
pub(super) struct ListLine {
    pub(super) row: usize,
    pub(super) depth: u16,
    pub(super) count: usize,
    pub(super) collapsed: bool,
    pub(super) thread_unread: bool,
    /// First message of the thread: the key for folding.
    pub(super) root: i64,
    /// Use the row that established the thread's position as its summary.
    pub(super) lead: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum View {
    AllInboxes,
    Folder(i64),
}

impl App {
    pub(super) fn merge_found(&mut self, generation: u64, mut ids: Vec<i64>) -> Result<()> {
        if generation != self.search_generation { return Ok(()); }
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

    pub(super) fn search_folders(&self) -> Vec<i64> {
        self.folders.iter().map(|f| f.id).collect()
    }

    pub(super) fn view_folders(&self, view: View) -> Vec<i64> {
        match view {
            View::AllInboxes => {
                self.folders.iter().filter(|f| f.special.as_deref() == Some("inbox")).map(|f| f.id).collect()
            }
            View::Folder(id) => vec![id],
        }
    }

    pub(super) fn reload_folders(&mut self) -> Result<()> {
        self.folders = self.store.configured_folders(&self.cfg)?;
        self.build_tree();
        Ok(())
    }

    pub(super) fn build_tree(&mut self) {
        let mut tree = thurn_store::folder_tree::build(&self.cfg, &self.folders);
        tree.retain(|n| !(1..n.key.len()).any(|l| self.collapsed.contains(&n.key[..l])));
        self.tree = tree;
        self.tree_sel = self.tree_sel.min(self.tree.len().saturating_sub(1));
    }

    pub(super) fn reload_rows(&mut self) -> Result<()> {
        self.load_view(self.view, self.query.clone(), false)
    }

    pub(super) fn load_view(&mut self, view: View, query: Option<String>, reset: bool) -> Result<()> {
        // Commit the view and its rows together, so a failed lookup leaves the old list usable.
        let rows = match &query {
            Some(q) => self.store.search(&self.cfg.resolve_search(q), Some(&self.search_folders()), SEARCH_LIMIT)?,
            None => self.store.list(&self.view_folders(view))?,
        };
        if reset || self.view != view || self.query != query {
            self.search_generation = self.search_generation.wrapping_add(1);
        }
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
    pub(super) fn load_ui_state(&mut self) {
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

    pub(super) fn save_ui_state(&self) {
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
        if thurn_base::save_ui_state(&path, &t).is_err() {
            log::warn!(path:% = path.display(); "Cannot save UI state");
        }
    }

    pub(super) fn show_mailbox(&self) -> bool {
        self.query.is_some() || self.view == View::AllInboxes
    }

    /// Sort `rows`; threads then follow the order of their first message.
    pub(super) fn apply_sort(&mut self) {
        let Some((col, asc)) = self.sort else {
            self.rows.sort_by_key(|r| std::cmp::Reverse(r.id));
            return;
        };
        let labels: HashMap<i64, String> =
            self.folders.iter().map(|f| (f.id, self.folder_label(f.id).to_lowercase())).collect();
        let key = |r: &Row| -> String {
            match col {
                Col::From => r.sender.to_lowercase(),
                Col::Subject => thurn_store::threads::base_subject(&r.subject),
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
    pub(super) fn cycle_sort(&mut self, col: Col) -> Result<()> {
        if col == Col::Mailbox && !self.show_mailbox() {
            self.status = "no Mailbox column in a single folder".into();
            return Ok(());
        }
        self.sort = next_sort(self.sort, col);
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
}

impl App {
    pub(super) fn cur(&self) -> Option<&Row> {
        self.lines.get(self.sel).and_then(|l| self.rows.get(l.row))
    }

    pub(super) fn cur_mut(&mut self) -> Option<&mut Row> {
        let i = self.lines.get(self.sel)?.row;
        self.rows.get_mut(i)
    }

    /// Use flat rows for search results. In threaded folders, collapsed conversations occupy one
    /// row.
    pub(super) fn rebuild_lines(&mut self, keep: Option<i64>) {
        let flat = |row: usize, id: i64| ListLine { row, depth: 0, count: 1, collapsed: false, thread_unread: false, root: id, lead: None };
        if !self.threaded || self.query.is_some() {
            self.lines = self.rows.iter().enumerate().map(|(i, r)| flat(i, r.id)).collect();
        } else {
            let built = thurn_store::threads::build(&self.rows);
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

    pub(super) fn folder_label(&self, fid: i64) -> String {
        self.folders
            .iter()
            .find(|f| f.id == fid)
            .map(|f| {
                let label = self.cfg.account_label(&f.account);
                if f.special.as_deref() == Some("inbox") { label.to_owned() } else { format!("{label}/{}", f.name) }
            })
            .unwrap_or_default()
    }

    pub(super) fn account_of(&self, fid: i64) -> Option<String> {
        self.folders.iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }


    pub(super) fn select(&mut self, i: usize) -> Result<()> {
        if self.lines.is_empty() {
            self.preview = None;
            return Ok(());
        }
        self.sel = i.min(self.lines.len() - 1);
        self.show_preview(false)
    }
}

impl App {
    pub(super) fn toggle_fold(&mut self) {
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
}

impl App {
    pub(super) fn toggle_folders(&mut self) {
        self.show_folders = !self.show_folders;
        self.save_ui_state();
        self.focus = if self.show_folders { Focus::Folders } else { Focus::List };
    }

    pub(super) fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Folders => Focus::List,
            Focus::List => Focus::Preview,
            Focus::Preview if self.show_folders => Focus::Folders,
            Focus::Preview => Focus::List,
        };
    }

    pub(super) fn folder_key(&mut self, k: KeyEvent) -> Result<()> {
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

    pub(super) fn toggle_node(&mut self) {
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

    pub(super) fn list_key(&mut self, k: KeyEvent) -> Result<()> {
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
}

impl App {
    pub(super) fn draw_folders(&mut self, f: &mut Frame, area: Rect) {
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

    pub(super) fn draw_list(&mut self, f: &mut Frame, area: Rect) {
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
}

fn next_sort(current: Sort, col: Col) -> Sort {
    match current {
        Some((c, true)) if c == col => Some((col, false)),
        Some((c, false)) if c == col => None,
        _ => Some((col, true)),
    }
}

#[test]
fn sort_cycle() {
    let asc = next_sort(None, Col::Date);
    assert_eq!(asc, Some((Col::Date, true)));
    assert_eq!(next_sort(asc, Col::Subject), Some((Col::Subject, true)));
    let desc = next_sort(asc, Col::Date);
    assert_eq!(desc, Some((Col::Date, false)));
    assert_eq!(next_sort(desc, Col::Date), None);
}

#[test]
fn rebuild_lines_folds_threads() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = mailbox(dir.path())?;
    app.threaded = true;
    app.query = None;
    for row in &mut app.rows {
        row.message_id = Some(format!("m{}@test", row.id));
        if row.id != 1 { row.refs = "m1@test".into(); }
    }
    app.rebuild_lines(Some(2));
    assert_eq!(app.lines.len(), 3);
    assert_eq!(app.cur().unwrap().id, 2);
    let root = app.lines[0].root;
    app.folded.insert(root);
    app.rebuild_lines(Some(root));
    assert_eq!(app.lines.len(), 1);
    assert_eq!(app.lines[0].count, 3);
    app.folded.clear();
    app.rebuild_lines(Some(root));
    assert_eq!(app.lines.len(), 3);
    assert_eq!(app.cur().unwrap().id, root);
    Ok(())
}
