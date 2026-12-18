//! Opt-in timings. Use fixed stage names only. Never include query text,
//! folder names, row IDs, URLs, addresses, or error details.
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

pub fn enable() {
    if std::env::var_os("THURN_PROFILE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let _ = START.set(Instant::now());
    }
}

pub fn startup(window: &gtk::ApplicationWindow) {
    use gtk::prelude::*;
    if let Some(start) = START.get() {
        report("window_present", *start, 1);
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

pub fn timed<T>(stage: &'static str, work: impl FnOnce() -> T) -> T {
    let timer = Timer::start();
    let result = work();
    timer.record(stage, 1);
    result
}

pub struct Timer(Option<Instant>);

impl Timer {
    pub fn start() -> Self {
        Self(START.get().map(|_| Instant::now()))
    }

    pub fn record(&self, stage: &'static str, count: usize) {
        if let Some(start) = self.0 {
            report(stage, start, count);
        }
    }
}

fn report(stage: &'static str, start: Instant, count: usize) {
    let Some(origin) = START.get() else { return };
    let now = Instant::now();
    eprintln!(
        "thurn-perf elapsed_us={} stage={stage} duration_us={} count={count}",
        (now - *origin).as_micros(),
        (now - start).as_micros(),
    );
}
