//! Fit the two text columns to the pane and provide a divider after the last column.
use super::MessageList;
use gtk::{gdk, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const GRIP: i32 = 9;
const MIN_WIDTH: i32 = 32;

// Keep the grip inside the viewport. A partially hidden column should shrink
// from the edge under the pointer, even before scrolling all the way right.
fn visible_edge(start: i32, end: i32, left: i32, right: i32) -> Option<(i32, i32)> {
    let edge = end.min(right);
    (edge - start.max(left) >= GRIP).then_some((edge, edge - start))
}

fn edge(view: &gtk::ColumnView, overlay: &gtk::Widget) -> Option<(gdk::Rectangle, i32)> {
    let header = view.first_child()?;
    let title = std::iter::successors(header.last_child(), |w| w.prev_sibling())
        .find(|w| w.get_visible() && w.is_child_visible())?;
    let bounds = title.compute_bounds(overlay)?;
    let viewport = view.compute_bounds(overlay)?;
    let (end, width) = visible_edge(
        bounds.x() as i32,
        (bounds.x() + bounds.width()) as i32,
        viewport.x() as i32,
        (viewport.x() + viewport.width()) as i32,
    )?;
    let rect = gdk::Rectangle::new(end - GRIP, bounds.y() as i32, GRIP, bounds.height() as i32);
    Some((rect, width))
}

const TEXT_COLUMNS: [&str; 2] = ["subject", "from"];
const MIN_TEXT: i32 = 64;

fn split_width(available: i32, preferred: [i32; 2], dragged: Option<(usize, i32)>) -> [i32; 2] {
    let total = available.max(2 * MIN_TEXT);
    let left = match dragged {
        Some((0, width)) => width,
        Some((_, width)) => total - width,
        None => {
            let [a, b] = preferred.map(|w| i64::from(w.max(1)));
            ((i64::from(total) * a + (a + b) / 2) / (a + b)) as i32
        }
    }
    .clamp(MIN_TEXT, total - MIN_TEXT);
    [left, total - left]
}

impl MessageList {
    pub fn preferred_width(&self, key: &str, column: &gtk::ColumnViewColumn) -> i32 {
        TEXT_COLUMNS
            .iter()
            .position(|k| *k == key)
            .map_or_else(|| column.fixed_width(), |i| self.text_widths.get()[i])
    }

    fn fit_columns(&self, scroll: &gtk::ScrolledWindow) {
        let text = TEXT_COLUMNS.map(|key| self.column(key).unwrap());
        self.text_widths.set(text.map(|c| c.fixed_width()));
        let text = text.map(|c| c.downgrade());
        let view = self.view.downgrade();
        let preferred = self.text_widths.clone();
        let applying = Rc::new(Cell::new(false));
        let pending = Rc::new(Cell::new(false));
        let dragged = Rc::new(Cell::new(None));
        // Adjustments can change during allocation. Coalesce signals and apply
        // the new widths outside GTK's layout pass, using the actual viewport
        // (which already excludes the scrollbar gutter).
        let schedule = move |resize: Option<(usize, i32)>| {
            if applying.get() {
                return;
            }
            if resize.is_some() {
                dragged.set(resize);
            }
            if pending.replace(true) {
                return;
            }
            let (pending, applying, dragged) = (pending.clone(), applying.clone(), dragged.clone());
            let (view, text, preferred) = (view.clone(), text.clone(), preferred.clone());
            gtk::glib::idle_add_local_once(move || {
                pending.set(false);
                let resize = dragged.take();
                let (Some(view), [Some(subject), Some(from)]) =
                    (view.upgrade(), text.map(|c| c.upgrade()))
                else {
                    return;
                };
                if view.width() <= 0 {
                    return;
                }
                let fixed: i32 = view
                    .columns()
                    .iter::<gtk::ColumnViewColumn>()
                    .flatten()
                    .filter(|c| c.is_visible() && c != &subject && c != &from)
                    .map(|c| c.fixed_width())
                    .sum();
                let available = view.width() - fixed;
                applying.set(true);
                match (subject.is_visible(), from.is_visible()) {
                    (true, true) => {
                        let widths = split_width(available, preferred.get(), resize);
                        if resize.is_some() {
                            preferred.set(widths);
                        }
                        subject.set_fixed_width(widths[0]);
                        from.set_fixed_width(widths[1]);
                    }
                    (true, false) => subject.set_fixed_width(available.max(MIN_TEXT)),
                    (false, true) => from.set_fixed_width(available.max(MIN_TEXT)),
                    (false, false) => {}
                }
                applying.set(false);
            });
        };
        for (key, column) in &self.columns {
            let index = TEXT_COLUMNS.iter().position(|k| k == key);
            let update = schedule.clone();
            column.connect_fixed_width_notify(move |c| update(index.map(|i| (i, c.fixed_width()))));
            let update = schedule.clone();
            column.connect_visible_notify(move |_| update(None));
        }
        scroll
            .hadjustment()
            .connect_page_size_notify(move |_| schedule(None));
    }

    pub fn scroller(&self) -> gtk::Overlay {
        // Paint the reserved scrollbar space with the list's theme background.
        let scroll = gtk::ScrolledWindow::builder()
            .child(&self.view)
            .css_classes(["view"])
            .build();
        self.fit_columns(&scroll);
        let overlay = gtk::Overlay::builder().child(&scroll).vexpand(true).build();
        let grip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        grip.add_css_class("column-grip");
        grip.set_cursor_from_name(Some("col-resize"));
        overlay.add_overlay(&grip);
        overlay.set_clip_overlay(&grip, true);

        let view = self.view.clone();
        overlay.connect_get_child_position(move |overlay, _| {
            Some(
                edge(&view, overlay.upcast_ref())
                    .map_or(gdk::Rectangle::new(-GRIP, 0, GRIP, 1), |e| e.0),
            )
        });
        let weak = overlay.downgrade();
        let reposition = move || {
            if let Some(overlay) = weak.upgrade() {
                overlay.queue_allocate();
            }
        };
        let update = reposition.clone();
        scroll
            .hadjustment()
            .connect_value_changed(move |_| update());
        let update = reposition.clone();
        self.view
            .columns()
            .connect_items_changed(move |_, _, _, _| update());
        for (_, column) in &self.columns {
            let update = reposition.clone();
            column.connect_fixed_width_notify(move |_| update());
            let update = reposition.clone();
            column.connect_visible_notify(move |_| update());
        }

        // Measure offsets in the stationary overlay as the grip moves.
        let gesture = gtk::GestureDrag::new();
        gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        let resizing = Rc::new(RefCell::new(None));
        let start = resizing.clone();
        let view = self.view.clone();
        let handle = grip.clone();
        gesture.connect_drag_begin(move |g, x, y| {
            let Some(widget) = g.widget() else { return };
            if widget.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() != Some(handle.upcast_ref()) {
                g.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let Some((_, width)) = edge(&view, &widget) else {
                return;
            };
            let Some(column) = view
                .columns()
                .iter::<gtk::ColumnViewColumn>()
                .flatten()
                .filter(|c| c.is_visible())
                .last()
            else {
                return;
            };
            start.replace(Some((column, width)));
            handle.add_css_class("dragging");
            g.set_state(gtk::EventSequenceState::Claimed);
        });
        let current = resizing.clone();
        let update = move |dx: f64| {
            if let Some((column, width)) = current.borrow().as_ref() {
                column.set_fixed_width((width + dx.round() as i32).max(MIN_WIDTH));
            }
        };
        let moving = update.clone();
        gesture.connect_drag_update(move |_, dx, _| moving(dx));
        gesture.connect_drag_end(move |_, dx, _| {
            if dx != 0.0 {
                update(dx);
            }
            if resizing.take().is_some() {
                grip.remove_css_class("dragging");
            }
        });
        overlay.add_controller(gesture);
        overlay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_column_leaves_spare_space_and_can_shrink_when_clipped() {
        assert_eq!(visible_edge(600, 740, 0, 800), Some((740, 140)));
        assert_eq!(visible_edge(660, 800, 0, 800), Some((800, 140)));
        assert_eq!(visible_edge(690, 830, 0, 800), Some((800, 110)));
        assert_eq!(visible_edge(820, 960, 0, 800), None);
        assert_eq!(visible_edge(-50, 90, 0, 800), Some((90, 140)));
    }
}
