//! Position the editor at the event the user opened, in calendar content coordinates.
use super::ui::{self, EventBounds, PopoverPosition as Placement};
use crate::Gui;
use slint::LogicalSize;
use thurn_pim::calendar::Occurrence;

/// A multi-day event can have several visible chips. Prefer the one clicked.
/// After a redraw, check the occurrence before reusing a display index.
pub fn target(g: &Gui, event: &Occurrence, preferred: i32) -> i32 {
    let shown = g.calendar.shown.borrow();
    let matches = |o: &Occurrence| o.calendar == event.calendar && o.url == event.url
        && o.uid == event.uid && o.start.instant == event.start.instant;
    if shown.get(preferred as usize).is_some_and(matches) { return preferred; }
    shown.iter().position(matches).map_or(-1, |i| i as i32)
}

fn place(event: &EventBounds, size: LogicalSize, screen: [f32; 4]) -> Placement {
    let [left, top, width, height] = screen;
    let (w, h) = (size.width, size.height);
    let (cx, cy) = (event.x + event.width / 2., event.y + event.height / 2.);
    let (x1, x2) = (event.x - 3., event.x + event.width + 3.);
    let (y1, y2) = (event.y - 3., event.y + event.height + 3.);
    let (west, east) = (x1 - left, left + width - x2);
    let (north, south) = (y1 - top, top + height - y2);
    // Wide events in Day view often leave room only above or below.
    let vertical = west.max(east) < w && north.max(south) - h > west.max(east) - w;
    let right = east >= w || east >= west;
    let below = south >= h || south >= north;
    let x = if vertical { cx - w / 2. } else if right { x2 } else { x1 - w };
    let y = if !vertical { cy - h / 2. } else if below { y2 } else { y1 - h };
    let x = x.clamp(left, left + (width - w).max(0.));
    let y = y.clamp(top, top + (height - h).max(0.));
    Placement {
        x, y, right, vertical, below,
        arrow_x: (cx - x).clamp(26., w - 26.),
        arrow_y: (cy - y).clamp(26., h - 26.),
    }
}

pub fn bind(calendar: &ui::CalendarWindow) {
    calendar.on_position_editor(|bounds, w, h, width, height| {
        place(&bounds, LogicalSize::new(w, h), [8., 8., width - 16., height - 16.])
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_event_and_flips_at_edges() {
        let at = |x, y, width| place(&EventBounds { x, y, width, height: 20. },
            LogicalSize::new(470., 540.), [-100., -70., 1300., 900.]);
        let p = at(240., 100., 110.);
        assert!(p.right && !p.vertical && p.x == 353. && p.y + p.arrow_y == 110.);
        let p = at(1000., 780., 110.);
        assert!(!p.right && !p.vertical && p.x == 527. && p.y + p.arrow_y == 790.);
        let p = at(200., 70., 950.);
        assert!(p.vertical && p.below && p.y == 93. && p.x + p.arrow_x == 675.);
        let p = at(200., 650., 950.);
        assert!(p.vertical && !p.below && p.y == 107.);
    }
}
