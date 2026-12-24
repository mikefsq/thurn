//! Opt-in input-to-redraw-dispatch probes. Upstream's software backend has no
//! successful-presentation hook: these timings stop before painting/presentation
//! and must not be compared directly with historical *_present_return timings.
use std::{cell::RefCell, time::Instant};
use thurn_app::profile;

#[derive(Clone, Copy)]
pub enum Kind { Reader, Reply }
#[derive(Default)]
struct Probe { start: Option<Instant>, ready: bool, ready_at: Option<Instant>, input: bool }
thread_local! { static PROBES: RefCell<[Probe; 2]> = RefCell::default(); }

pub fn begin(kind: Kind) {
    if profile::origin().is_none() { return; }
    PROBES.with_borrow_mut(|p| {
        let p = &mut p[kind as usize];
        if p.input { p.input = false; return; }
        p.start = Some(Instant::now());
        p.ready = false;
        p.ready_at = None;
    });
}

/// Include the row-selection callback before the reader's async work begins.
pub fn input<T>(kind: Kind, work: impl FnOnce() -> T) -> T {
    if profile::origin().is_none() { return work(); }
    begin(kind);
    PROBES.with_borrow_mut(|p| p[kind as usize].input = true);
    let value = work();
    PROBES.with_borrow_mut(|p| {
        let p = &mut p[kind as usize];
        // Clicking an already selected row may not start any new render.
        if p.input { p.start = None; p.input = false; }
    });
    value
}
pub fn ready(kind: Kind) {
    if profile::origin().is_some() { PROBES.with_borrow_mut(|p| { p[kind as usize].ready = true; p[kind as usize].ready_at = Some(Instant::now()); }); }
}
#[cfg(all(target_os = "linux", feature = "mail", feature = "compose"))]
pub fn pending(kind: Kind) -> bool { PROBES.with_borrow(|p| p[kind as usize].start.is_some()) }

pub fn redraw(kind: Kind) {
    if profile::origin().is_none() { return; }
    PROBES.with_borrow_mut(|p| {
        let p = &mut p[kind as usize];
        if p.start.is_some() && p.ready {
            if let Some(ready) = p.ready_at.take() {
                profile::report(match kind { Kind::Reader => "reader_ready_to_redraw", Kind::Reply => "reply_ready_to_redraw" }, ready, 1);
            }
            if let Some(start) = p.start.take() {
                profile::report(match kind {
                    Kind::Reader => "reader_selection_to_redraw_dispatch",
                    Kind::Reply => "reply_to_redraw_dispatch",
                }, start, 1);
            }
            p.ready = false;
        }
    });
}
