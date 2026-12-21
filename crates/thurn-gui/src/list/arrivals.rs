//! Keeps new mail visible while the list is at or near the top.
use super::*;

/// Rows scrolled off the top that still count as reading the newest mail.
/// Further down, the rows on screen stay where they are.
const NEAR_TOP: f64 = 3.0;

/// The top of the list before a refresh.
pub(crate) struct Top {
    scrolled: bool,
    /// Conversations at the top: message ID and line.
    roots: Vec<(i64, u32)>,
}

impl MessageList {
    /// `None` when the list is scrolled away from its newest rows.
    pub(crate) fn near_top(&self) -> Option<Top> {
        let offset = self.pending_scroll.get().map_or_else(|| self.scroll_rows(), |(_, offset)| offset);
        if self.len() == 0 || offset > NEAR_TOP { return None; }
        let model = self.lines();
        let roots = (0..=offset as u32)
            .filter_map(|pos| item_of(&model.item(pos)?).filter(|i| i.depth == 0).map(|i| (i.row.id, pos)))
            .collect();
        Some(Top { scrolled: offset > 0.0, roots })
    }

    /// Scroll up to rows a refresh added above the ones that were visible.
    /// GTK otherwise holds the old rows in place and the new ones stay hidden.
    pub(crate) fn show_arrivals(&self, top: Option<Top>) {
        let Some(top) = top.filter(|_| self.len() > 0) else { return };
        let model = self.lines();
        let moved = top.roots.iter().any(|&(id, pos)| model.line_of(id).is_some_and(|p| p as u32 > pos));
        // A reply to the first conversation replaces its row without moving it.
        let replied = top.roots.first().is_some_and(|&(id, pos)| pos == 0
            && matches!(model.place(id), Some(model::Place::Reply(..)))
            && model.line_of(id).is_none());
        if !top.scrolled || moved || replied {
            self.pending_scroll.set(None);
            self.view.scroll_to(0, None, gtk::ListScrollFlags::empty(), None);
        }
    }
}
