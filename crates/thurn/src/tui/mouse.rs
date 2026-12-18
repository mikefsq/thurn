use super::*;

/// Pane bounds used for mouse input.
#[derive(Default)]
pub(super) struct Hit {
    pub(super) folders: Option<Rect>,
    pub(super) folders_top: usize,
    pub(super) list: Rect,
    /// Header cells: x range and column.
    pub(super) cols: Vec<(u16, u16, Col)>,
    pub(super) preview: Rect,
    /// Pop-up (move / attachments / help / accounts) and the row of its first item.
    pub(super) popup: Option<(Rect, u16)>,
    /// First item shown in a scrolled pop-up list (links).
    pub(super) popup_top: usize,
    /// Last left click (time, column, row), for double clicks.
    pub(super) last_click: Option<(Instant, u16, u16)>,
    pub(super) dragging: Option<Pane>,
    pub(super) bars: Vec<Bar>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Pane {
    Folders,
    List,
    Preview,
}

/// A scroll bar in a pane's right border: `track` is one column wide.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bar {
    pub(super) pane: Pane,
    pub(super) track: Rect,
    pub(super) total: usize,
    pub(super) view: usize,
    pub(super) offset: usize,
}

impl Bar {
    /// Thumb start row (relative to the track) and length.
    pub(super) fn thumb(&self) -> (u16, u16) {
        let h = self.track.height as usize;
        if h == 0 { return (0, 0); }
        let len = (h * self.view / self.total.max(1)).clamp(1, h);
        let room = self.total.saturating_sub(self.view).max(1);
        let start = (h - len) * self.offset.min(room) / room;
        (start as u16, len as u16)
    }

    /// The offset that puts the thumb's top at row `y` (dragging).
    pub(super) fn offset_at(&self, y: u16) -> usize {
        if self.track.height == 0 { return self.offset; }
        let (_, len) = self.thumb();
        let span = (self.track.height - len).max(1) as usize;
        let rel = (y.saturating_sub(self.track.y) as usize).min(span);
        rel * self.total.saturating_sub(self.view) / span
    }

    pub(super) fn draw(&self, f: &mut Frame) {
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

impl App {
    pub(super) fn on_mouse(&mut self, m: MouseEvent) -> Result<()> {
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
    pub(super) fn page(&mut self, pane: Pane, down: bool) -> Result<()> {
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
    pub(super) fn scroll_to(&mut self, pane: Pane, offset: usize) -> Result<()> {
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
}

#[test]
fn bar_thumb_geometry() {
    let bar = Bar { pane: Pane::List, track: Rect::new(0, 2, 1, 10), total: 100, view: 20, offset: 0 };
    for (offset, start) in [(0, 0), (50, 5), (80, 8), (100, 8)] {
        assert_eq!(Bar { offset, ..bar }.thumb(), (start, 2));
    }
}
