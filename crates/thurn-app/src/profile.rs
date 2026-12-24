//! Opt-in timings. Use fixed stage names only. Never include query text,
//! folder names, row IDs, URLs, addresses, or error details.
use std::sync::OnceLock;
use std::time::Instant;
use std::io::Write;

static START: OnceLock<Instant> = OnceLock::new();

pub fn enable() {
    if std::env::var_os("THURN_PROFILE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let _ = START.set(Instant::now());
    }
}

pub fn origin() -> Option<Instant> { START.get().copied() }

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

pub fn report(stage: &'static str, start: Instant, count: usize) {
    let Some(origin) = START.get() else { return };
    let now = Instant::now();
    // One write keeps worker and GUI records from interleaving mid-line.
    let line = format!(
        "thurn-perf elapsed_us={} stage={stage} duration_us={} count={count}\n",
        (now - *origin).as_micros(),
        (now - start).as_micros(),
    );
    let _ = std::io::stderr().write_all(line.as_bytes());
}
