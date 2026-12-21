//! Use the width actually allocated by GTK, including the current theme and text size.
use gtk::prelude::*;

pub(crate) fn caption(text: &str, field: &impl IsA<gtk::Widget>) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(1.0)
        .justify(gtk::Justification::Right)
        .wrap(true)
        .max_width_chars(18)
        .css_classes(["dim"])
        .build();
    label.set_mnemonic_widget(Some(field));
    label
}

// Keep secondary actions in their original positions at full width. The compact
// menu invokes the same buttons, including their current label and sensitivity.
pub(crate) fn toolbar(bar: &gtk::Box, secondary: &[(&gtk::Button, &str)]) -> gtk::ScrolledWindow {
    toolbar_with_menu(bar, secondary, None)
}

pub(crate) fn toolbar_with_menu(
    bar: &gtk::Box,
    secondary: &[(&gtk::Button, &str)],
    extras: Option<&gtk::Box>,
) -> gtk::ScrolledWindow {
    let items = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let popup = gtk::Popover::builder().child(&items).build();
    let more = gtk::MenuButton::builder()
        .label("More")
        .popover(&popup)
        .build();
    more.update_property(&[gtk::accessible::Property::Label("More toolbar actions")]);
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
    if let Some(extras) = extras {
        items.append(extras);
    }
    more.set_visible(permanent);
    let scroll = gtk::ScrolledWindow::builder()
        .child(bar)
        .vscrollbar_policy(gtk::PolicyType::Never)
        // Watch the viewport width, but never draw a scrollbar over the
        // buttons, even for the frame before they move into More.
        .hscrollbar_policy(gtk::PolicyType::External)
        .build();
    bar.bind_property("visible", &scroll, "visible")
        .sync_create()
        .build();
    let weak = bar.downgrade();
    let viewport = scroll.downgrade();
    let update = std::rc::Rc::new(move || {
        let (Some(bar), Some(viewport)) = (weak.upgrade(), viewport.upgrade()) else { return };
        let page = viewport.hadjustment().page_size();
        if page <= 0. { return; }
        let width = |w: &gtk::Widget| w.measure(gtk::Orientation::Horizontal, -1).0;
        let mut needed = width(bar.upcast_ref());
        let collapsed = slots[0].0.visible_child_name().as_deref() == Some("space");
        if collapsed {
            // Reserve the compact row so further shrinking can't hide primary actions.
            if viewport.min_content_width() != needed {
                viewport.set_min_content_width(needed);
            }
            if !permanent {
                needed -= width(more.upcast_ref()) + bar.spacing();
            }
            for (slot, button) in &slots {
                needed += width(button.upcast_ref()) - width(slot.upcast_ref());
            }
        }
        let compact = page < f64::from(needed);
        if compact == collapsed {
            return;
        }
        let focus = slots.iter().any(|(_, b)| b.has_focus());
        let restore = !permanent && !compact && more.root().and_then(|r| r.focus())
            .is_some_and(|w| w == more || w.is_ancestor(&more));
        if !compact {
            more.popdown();
            viewport.set_min_content_width(-1);
        }
        more.set_visible(permanent || compact);
        for (slot, _) in &slots {
            slot.set_visible_child_name(if compact { "space" } else { "action" });
        }
        if compact && focus {
            more.grab_focus();
        } else if restore {
            for (_, button) in &slots {
                if button.is_sensitive() && button.grab_focus() { break; }
            }
        }
    });
    // GTK emits changed during allocation. Switching stack children there
    // can leave the viewport stuck at the previous, wider toolbar size.
    let pending = std::rc::Rc::new(std::cell::Cell::new(false));
    scroll.hadjustment().connect_changed(move |_| {
        if pending.replace(true) { return; }
        let (pending, update) = (pending.clone(), update.clone());
        gtk::glib::idle_add_local_once(move || {
            pending.set(false);
            update();
        });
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

#[test]
#[ignore = "requires isolated GTK, GNUPGHOME and an empty THURN_HOME"]
fn responsive_window_matrix() -> anyhow::Result<()> {
    use crate::{
        live::tests::{test_mailboxes, wait},
        local_pim_test::find,
    };
    let (_app, g, db, first, _) = test_mailboxes()?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
    db.store_body(
        first,
        200,
        b"From: someone@example.org\r\nSubject: Test\r\n\r\nBody",
    )?;
    let id = db.ids_for_uids(first, &[200])?[0];
    g.list.go_to(id);
    wait(|| g.preview.account.is_mapped());
    crate::msgwin::MessageWindow::open(&g, db.row(id)?.unwrap());
    let message = g
        .windows
        .messages
        .borrow()
        .last()
        .unwrap()
        .upgrade()
        .unwrap();
    // The reader publishes its header and controls after the first frame.
    // Wait for the actual message before resizing all nine windows.
    wait(|| message.pane().p.text_btn.is_mapped());
    g.open_mailto("mailto:test@example.org?subject=Test");
    let compose = g
        .send_queue
        .composers
        .borrow()
        .last()
        .unwrap()
        .window()
        .clone();
    let calendar = g.calendar_window();
    let people = g.address_book();
    g.activity_window();
    g.connection_doctor();
    assert!(std::env::var_os("GNUPGHOME").is_some());
    g.keys_window();
    crate::settings::Settings::open(&g);
    let titled = |title: &str| {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.title().is_some_and(|s| s.starts_with(title)))
            .unwrap_or_else(|| panic!("missing {title}"))
    };
    let windows = [
        (g.window.clone().upcast::<gtk::Window>(), "win.compose"),
        (message.window.clone(), "Text"),
        (compose, "Send"),
        (calendar.window.clone(), "Today"),
        (people.window.clone(), "New Contact"),
        (titled("Settings"), "Save"),
        (titled("Activity"), "Clear"),
        (titled("Connection Doctor"), "Start"),
        (titled("Keys"), "Import…"),
    ];
    let settings = g.window.settings();
    settings.set_gtk_theme_name(Some("Adwaita"));
    for dark in [false, true] {
        settings.set_gtk_application_prefer_dark_theme(dark);
        for pt in [10, 14] {
            g.interface_points.set(Some(pt));
            g.apply_text_sizes();
            for (width, height) in [(1100, 760), (1440, 900)] {
                for (w, action) in &windows {
                    let case = format!("{action} {width}×{height} {pt}pt dark={dark}");
                    // Wayland may suspend frame callbacks on fully covered windows.
                    // Present each window and wait for its own layout before measuring.
                    w.set_visible(false);
                    w.set_default_size(width, height);
                    w.present();
                    let start = std::time::Instant::now();
                    let resized = || {
                        w.is_mapped()
                            && (width - 60..=width).contains(&w.width())
                            && (height - 60..=height).contains(&w.height())
                    };
                    wait(|| start.elapsed().as_secs() >= 4
                        || (resized() && (g.window.color().green() > 0.5) == dark));
                    assert_eq!(g.window.color().green() > 0.5, dark, "theme was not applied");
                    assert!(
                        resized(),
                        "{case} got {}×{}",
                        w.width(),
                        w.height()
                    );
                    let button = find(w.upcast_ref(), &|b: &gtk::Button| {
                        b.is_mapped()
                            && (b.action_name().as_deref() == Some(*action)
                                || b.label().as_deref() == Some(*action))
                    })
                    .unwrap_or_else(|| panic!("missing {case}"));
                    if *action == "Send" || *action == "win.compose" {
                        let toolbar = button.ancestor(gtk::ScrolledWindow::static_type())
                            .and_downcast::<gtk::ScrolledWindow>().unwrap();
                        assert_eq!(toolbar.hscrollbar_policy(), gtk::PolicyType::External, "{case}");
                        assert!(!toolbar.hscrollbar().is_mapped(), "{case}");
                        let a = toolbar.hadjustment();
                        wait(|| a.page_size() > 0. && a.upper() <= a.page_size());
                    }
                    let r = button.compute_bounds(w).unwrap();
                    assert!(
                        r.x() >= 0.
                            && r.y() >= 0.
                            && r.x() + r.width() <= w.width() as f32
                            && r.y() + r.height() <= w.height() as f32,
                        "{case} {r:?}"
                    );
                }
            }
        }
    }
    Ok(())
}
