//! The message menu, row context menu and detached viewers share the same edits.
use crate::{Gui, Row, bulk, store};
use gtk::{gio, glib, prelude::*};
use std::rc::Rc;
use thurn_core::{
    compose::Priority,
    store::{FlagColor, Mark},
};

pub(super) fn color_hex(color: FlagColor) -> &'static str {
    match color {
        FlagColor::Orange => "#ff9500",
        FlagColor::Red => "#ff453a",
        FlagColor::Purple => "#8e63ed",
        FlagColor::Blue => "#3299ed",
        FlagColor::Yellow => "#ffcf30",
        FlagColor::Green => "#34c759",
        FlagColor::Gray => "#929298",
    }
}

// Keep the menu model plain for native menus. Some GTK versions display
// markup in GMenu labels verbatim, so color just our flag glyphs on GTK.
pub(super) fn color_flags(widget: &gtk::Widget) {
    if let Some(label) = widget.downcast_ref::<gtk::Label>()
        && let Some(color) = label.text().strip_prefix("⚑   ").and_then(FlagColor::named)
    {
        label.set_markup(&format!(
            r#"<span foreground="{}" size="larger">⚑</span>   {}"#,
            color_hex(color),
            color.name()
        ));
    }
    for child in std::iter::successors(widget.first_child(), |w| w.next_sibling()) {
        color_flags(&child);
    }
}

pub(super) fn menu() -> gio::Menu {
    let flags = gio::Menu::new();
    for color in FlagColor::ALL {
        let name = color.name();
        flags.append(
            Some(&format!("⚑   {name}")),
            Some(&format!("win.flag-color::{name}")),
        );
    }
    let controls = gio::Menu::new();
    controls.append(Some("Clear Flag"), Some("win.flag-color::clear"));
    controls.append(Some("Toggle Flag"), Some("win.toggle-flag"));
    flags.append_section(None, &controls);

    let priorities = gio::Menu::new();
    for (label, key) in [
        ("↓   Low", "low"),
        ("!    Normal", "normal"),
        ("!!   High", "high"),
    ] {
        priorities.append(Some(label), Some(&format!("win.set-priority::{key}")));
    }
    let reset = gio::Menu::new();
    reset.append(
        Some("Use Original Priority"),
        Some("win.set-priority::original"),
    );
    priorities.append_section(None, &reset);

    let menu = gio::Menu::new();
    menu.append_submenu(Some("Flag"), &flags);
    menu.append_submenu(Some("Set Priority"), &priorities);
    menu
}

pub(super) fn parse(action: &str, value: Option<&glib::Variant>) -> Option<Mark> {
    Some(match (action, value?.str()?) {
        ("flag-color", "clear") => Mark::Flag(None),
        ("flag-color", color) => Mark::Flag(Some(FlagColor::named(color)?)),
        ("set-priority", "low") => Mark::Priority(Some(Priority::Low)),
        ("set-priority", "normal") => Mark::Priority(Some(Priority::Normal)),
        ("set-priority", "high") => Mark::Priority(Some(Priority::High)),
        ("set-priority", "original") => Mark::Priority(None),
        _ => return None,
    })
}

pub(super) fn install(gui: &Rc<Gui>) {
    for key in ["flag-color", "set-priority"] {
        let action = gio::SimpleAction::new(key, Some(glib::VariantTy::STRING));
        let weak = Rc::downgrade(gui);
        action.connect_activate(move |_, value| {
            let (Some(g), Some(mark)) = (weak.upgrade(), parse(key, value)) else {
                return;
            };
            if g.large_selection() {
                g.bulk_selected(bulk::Change::Mark(mark), false);
                return;
            }
            let rows = g.list.selected_all();
            if let Err(e) = g.apply_mark(rows, mark) {
                g.set_status(&format!("Could not update messages: {e:#}"), true);
            }
        });
        gui.window.add_action(&action);
    }
}

impl Gui {
    pub(super) fn apply_mark(&self, mut rows: Vec<Row>, mark: Mark) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.store.set_mark(&rows, mark)?;
        match mark {
            Mark::Flag(color) => {
                let recolored = rows.iter().any(|r| r.flags & store::FLAGGED != 0 && color.is_some());
                for row in &mut rows {
                    row.flag_color = color.unwrap_or_default();
                    if (row.flags & store::FLAGGED != 0) == color.is_some() {
                        self.list.update(row.clone());
                    }
                }
                // Color changes on an existing flag need no server command.
                self.set_flags(rows, store::FLAGGED, color.is_some());
                if recolored {
                    self.folder_state.dirty.set(true);
                    self.rows.dirty.set(true);
                    crate::dispatch::wake();
                }
            }
            Mark::Priority(_) => {
                if !self.list.is_paged()
                    && matches!(
                        self.list.sort_order(),
                        Some((store::browse::SortKey::Priority, _))
                    )
                {
                    self.reload_rows();
                } else {
                    self.refresh_rows();
                }
            }
        }
        Ok(())
    }
}
