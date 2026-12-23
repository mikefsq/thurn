//! Opt-in window timings.
use std::time::Instant;
pub use thurn_app::profile::{Timer, enable, timed};
use thurn_app::profile::{origin, report};

pub fn startup(window: &gtk::ApplicationWindow) {
    use gtk::prelude::*;
    if let Some(start) = origin() {
        report("window_present", start, 1);
        let previous = std::cell::Cell::new(Instant::now());
        window.add_tick_callback(move |_, _| {
            let last = previous.replace(Instant::now());
            if last.elapsed() > std::time::Duration::from_millis(100) {
                report("main_loop_stall", last, 1);
            }
            gtk::glib::ControlFlow::Continue
        });
    }
}
