//! Use the width actually allocated by GTK, including the current theme and text size.
use gtk::prelude::*;

// Keep secondary actions in their original positions at full width. The compact
// menu invokes the same buttons, including their current label and sensitivity.
pub(crate) fn toolbar(bar: &gtk::Box, secondary: &[(&gtk::Button, &str)]) -> gtk::ScrolledWindow {
    toolbar_with_menu(bar, secondary, None)
}

pub(crate) fn toolbar_with_menu(bar: &gtk::Box, secondary: &[(&gtk::Button, &str)], extras: Option<&gtk::Box>) -> gtk::ScrolledWindow {
    let items = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let popup = gtk::Popover::builder().child(&items).build();
    let more = gtk::MenuButton::builder()
        .label("More")
        .popover(&popup)
        .build();
    let mut slots = Vec::new();
    for &(button, label) in secondary {
        let slot = gtk::Stack::builder().hhomogeneous(false).build();
        bar.insert_child_after(&slot, Some(button));
        bar.remove(button);
        slot.add_named(button, Some("action"));
        slot.add_named(
            &gtk::Box::new(gtk::Orientation::Horizontal, 0),
            Some("space"),
        );
        let item = gtk::Button::builder()
            .label(label)
            .halign(gtk::Align::Fill)
            .css_classes(["flat"])
            .build();
        if label.is_empty() {
            button
                .bind_property("label", &item, "label")
                .sync_create()
                .build();
        }
        for key in ["sensitive", "visible", "tooltip-text"] {
            button.bind_property(key, &item, key).sync_create().build();
        }
        let (popover, target) = (popup.downgrade(), button.downgrade());
        item.connect_clicked(move |_| {
            if let (Some(pop), Some(b)) = (popover.upgrade(), target.upgrade()) {
                pop.popdown();
                if b.is_sensitive() {
                    b.emit_clicked();
                }
            }
        });
        items.append(&item);
        slots.push((slot, button.clone()));
    }
    bar.insert_child_after(&more, Some(&slots.last().unwrap().0));
    let permanent = extras.is_some();
    if let Some(extras) = extras { items.append(extras); }
    more.set_visible(permanent);
    let scroll = gtk::ScrolledWindow::builder()
        .child(bar)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .overlay_scrolling(true)
        .build();
    bar.bind_property("visible", &scroll, "visible")
        .sync_create()
        .build();
    let weak = bar.downgrade();
    scroll.hadjustment().connect_changed(move |a| {
        let Some(bar) = weak.upgrade() else { return };
        let width = |w: &gtk::Widget| w.measure(gtk::Orientation::Horizontal, -1).0;
        let mut needed = width(bar.upcast_ref());
        let collapsed = slots[0].0.visible_child_name().as_deref() == Some("space");
        if collapsed {
            if !permanent { needed -= width(more.upcast_ref()) + bar.spacing(); }
            for (slot, button) in &slots {
                needed += width(button.upcast_ref()) - width(slot.upcast_ref());
            }
        }
        let compact = a.page_size() < f64::from(needed);
        if compact == collapsed {
            return;
        }
        let focus = slots.iter().any(|(_, b)| b.has_focus());
        if !compact {
            more.popdown();
        }
        more.set_visible(permanent || compact);
        for (slot, _) in &slots {
            slot.set_visible_child_name(if compact { "space" } else { "action" });
        }
        if compact && focus {
            more.grab_focus();
        }
    });
    scroll
}

// Change only grid coordinates. Reparenting controls would interrupt editing
// and invalidate the order of the unsaved-settings snapshot.
pub(crate) fn fields(grid: &gtk::Grid, scroll: &gtk::ScrolledWindow) {
    let Some(layout) = grid.layout_manager() else {
        return;
    };
    let mut cells = Vec::new();
    for w in std::iter::successors(grid.first_child(), |w| w.next_sibling()) {
        let (col, row, span, height) = grid.query_child(&w);
        if col + span > 2 || height != 1 {
            return;
        }
        let Some(cell) = layout
            .layout_child(&w)
            .downcast::<gtk::GridLayoutChild>()
            .ok()
        else {
            return;
        };
        let label = w
            .downcast::<gtk::Label>()
            .ok()
            .filter(|_| col == 0 && span == 1);
        cells.push((cell, col, row, span, label));
    }
    let weak = grid.downgrade();
    let stacked = std::cell::Cell::new(false);
    let width = scroll.hadjustment().downgrade();
    let update = std::rc::Rc::new(move || {
        let Some(a) = width.upgrade() else { return };
        let Some(grid) = weak.upgrade() else { return };
        let em = grid.create_pango_layout(Some("M")).pixel_size().0;
        let narrow = a.page_size() < f64::from(40 * em + 40);
        if narrow == stacked.replace(narrow) {
            return;
        }
        for (cell, col, row, span, label) in &cells {
            cell.set_row(if narrow { 2 * row + col } else { *row });
            cell.set_column(if narrow { 0 } else { *col });
            cell.set_column_span(if narrow { 2 } else { *span });
            if let Some(l) = label {
                l.set_xalign(if narrow { 0. } else { 1. });
                l.set_justify(if narrow {
                    gtk::Justification::Left
                } else {
                    gtk::Justification::Right
                });
            }
        }
    });
    for adj in [scroll.hadjustment(), scroll.vadjustment()] {
        let update = update.clone();
        adj.connect_changed(move |_| update());
    }
}
