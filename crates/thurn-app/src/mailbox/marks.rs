//! Flag colors and message priorities.
use crate::{App, compose::Priority, store::{self, FlagColor, Mark, Row}};

pub fn color_hex(color: FlagColor) -> &'static str {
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

pub fn parse(action: &str, value: &str) -> Option<Mark> {
    Some(match (action, value) {
        ("flag-color", "clear") => Mark::Flag(None),
        ("flag-color", color) => Mark::Flag(Some(FlagColor::named(color)?)),
        ("set-priority", "low") => Mark::Priority(Some(Priority::Low)),
        ("set-priority", "normal") => Mark::Priority(Some(Priority::Normal)),
        ("set-priority", "high") => Mark::Priority(Some(Priority::High)),
        ("set-priority", "original") => Mark::Priority(None),
        _ => return None,
    })
}

impl App {
    pub fn apply_mark(&self, mut rows: Vec<Row>, mark: Mark) -> anyhow::Result<()> {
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
                        self.ui(|ui| ui.row_changed(row.clone()));
                    }
                }
                // Color changes on an existing flag need no server command.
                self.set_flags(rows, store::FLAGGED, color.is_some());
                if recolored {
                    self.folder_state.dirty.set(true);
                    self.ui(|ui| ui.rows_stale(None));
                }
            }
            Mark::Priority(_) => {
                self.ui(|ui| ui.priorities_changed());
            }
        }
        Ok(())
    }
}
