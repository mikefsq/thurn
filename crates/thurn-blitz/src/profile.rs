//! Opt-in fixed-label worker timings; no document data or inherited environment.
use std::{io::Write, sync::OnceLock, time::Instant};
static START: OnceLock<Instant> = OnceLock::new();
pub fn enable() {
    if std::env::args_os().any(|a| a == "--profile-renderer") { let _ = START.set(Instant::now()); }
}
pub fn timed<T>(stage: &'static str, work: impl FnOnce() -> T) -> T {
    let start = START.get().map(|_| Instant::now());
    let value = work();
    if let Some(start) = start {
        let line = format!("thurn-render-perf pid={} stage={stage} duration_us={}\n", std::process::id(), start.elapsed().as_micros());
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    value
}
