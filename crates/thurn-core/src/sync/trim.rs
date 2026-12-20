//! Share one quiet period and cooldown across browsing, composers, PIM sync and downloads.
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::time::Instant;

const QUIET: Duration = Duration::from_secs(10);
const COOLDOWN: Duration = Duration::from_secs(60);
const MIN_BYTES: usize = 16 << 20;
const MIN_MESSAGES: usize = 100;

#[derive(Default, Debug, PartialEq)]
struct Work {
    bytes: usize,
    messages: usize,
    browsed: bool,
    composer_closed: bool,
    pim_sync_finished: bool,
}

#[derive(Default)]
struct Burst {
    work: Work,
    last: Option<Instant>,
    trimmed: Option<Instant>,
    scheduled: bool,
}

impl Burst {
    // Return a deadline only to the first caller that crosses a threshold.
    fn record(&mut self, now: Instant, work: Work) -> Option<Instant> {
        if !self.scheduled && self.last.is_some_and(|t| now - t >= QUIET) {
            self.work = Work::default();
        }
        self.last = Some(now);
        self.work.bytes = self.work.bytes.saturating_add(work.bytes);
        self.work.messages = self.work.messages.saturating_add(work.messages);
        self.work.browsed |= work.browsed;
        self.work.composer_closed |= work.composer_closed;
        self.work.pim_sync_finished |= work.pim_sync_finished;
        if self.scheduled
            || (!self.work.browsed
                && !self.work.composer_closed
                && !self.work.pim_sync_finished
                && self.work.bytes < MIN_BYTES
                && self.work.messages < MIN_MESSAGES)
        {
            return None;
        }
        self.scheduled = true;
        Some(self.deadline())
    }

    fn deadline(&self) -> Instant {
        let idle = self.last.expect("scheduled after activity") + QUIET;
        self.trimmed.map_or(idle, |t| idle.max(t + COOLDOWN))
    }

    fn take_if_idle(&mut self, now: Instant) -> Result<Work, Instant> {
        let deadline = self.deadline();
        if now < deadline {
            return Err(deadline);
        }
        self.trimmed = Some(now);
        self.scheduled = false;
        Ok(std::mem::take(&mut self.work))
    }
}

#[derive(Clone)]
pub(super) struct Activity {
    state: Arc<Mutex<Burst>>,
    runtime: Handle,
}

impl Activity {
    pub(super) fn new(runtime: &Handle) -> Self {
        Self {
            state: Default::default(),
            runtime: runtime.clone(),
        }
    }

    pub(super) fn downloaded(&self, messages: usize, bytes: usize) {
        self.record(Work {
            messages,
            bytes,
            ..Work::default()
        });
    }

    pub(super) fn browsed(&self) {
        self.record(Work {
            browsed: true,
            ..Work::default()
        });
    }

    pub(super) fn composer_closed(&self) {
        self.record(Work { composer_closed: true, ..Work::default() });
    }

    pub(super) fn pim_sync_finished(&self) {
        self.record(Work { pim_sync_finished: true, ..Work::default() });
    }

    fn record(&self, work: Work) {
        let Some(mut deadline) = self.state.lock().unwrap().record(Instant::now(), work) else {
            return;
        };
        let state = self.state.clone();
        // GTK calls us outside the Tokio runtime. Use the engine's handle.
        self.runtime.spawn(async move {
            let Work { messages, bytes, browsed, composer_closed, pim_sync_finished } = loop {
                tokio::time::sleep_until(deadline).await;
                match state.lock().unwrap().take_if_idle(Instant::now()) {
                    Ok(totals) => break totals,
                    Err(later) => deadline = later,
                }
            };
            tokio::task::spawn_blocking(move || {
                let start = Instant::now();
                // SAFETY: malloc_trim is thread-safe and accepts a padding size in bytes.
                let released = unsafe { libc::malloc_trim(0) } != 0;
                log::debug!(
                    "malloc_trim after {messages} messages ({bytes} bytes), browsed={browsed}, composer_closed={composer_closed}, pim_sync_finished={pim_sync_finished}, released={released}, elapsed={:?}",
                    start.elapsed()
                );
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn downloads(messages: usize, bytes: usize) -> Work {
        Work {
            messages,
            bytes,
            ..Work::default()
        }
    }

    fn browsing() -> Work {
        Work {
            browsed: true,
            ..Work::default()
        }
    }

    #[test]
    fn downloads_share_one_timer_and_delay_trim_until_quiet() {
        let mut burst = Burst::default();
        let t = Instant::now();
        assert_eq!(burst.record(t, downloads(99, 1)), None);
        let deadline = burst.record(t, downloads(1, 2)).unwrap();
        assert_eq!(deadline, t + QUIET);
        assert_eq!(burst.record(t + QUIET / 2, downloads(2, 3)), None);
        let later = burst.take_if_idle(deadline).unwrap_err();
        assert_eq!(later, deadline + QUIET / 2);
        assert_eq!(burst.take_if_idle(later), Ok(downloads(102, 6)));
        assert_eq!(
            burst.record(later, downloads(1, MIN_BYTES)),
            Some(later + COOLDOWN)
        );
        assert_eq!(burst.take_if_idle(later + QUIET), Err(later + COOLDOWN));
        assert_eq!(
            burst.take_if_idle(later + COOLDOWN),
            Ok(downloads(1, MIN_BYTES))
        );
    }

    #[test]
    fn unrelated_small_downloads_do_not_accumulate() {
        let mut burst = Burst::default();
        let t = Instant::now();
        assert_eq!(burst.record(t, downloads(60, MIN_BYTES / 2)), None);
        assert_eq!(burst.record(t + QUIET, downloads(60, MIN_BYTES / 2)), None);
    }

    #[test]
    fn pim_jobs_coalesce_and_reschedule_after_an_earlier_trim() {
        let mut burst = Burst::default();
        let t = Instant::now();
        let finished = || Work { pim_sync_finished: true, ..Work::default() };
        assert_eq!(burst.record(t, browsing()), Some(t + QUIET));
        assert_eq!(burst.take_if_idle(t + QUIET), Ok(browsing()));
        // Calendar/tasks finish after browsing already trimmed. Contacts finish
        // later, near the cooldown: all must use one timer and a fresh quiet period.
        assert_eq!(burst.record(t + QUIET * 2, finished()), Some(t + QUIET + COOLDOWN));
        let contacts = t + COOLDOWN + QUIET / 2;
        assert_eq!(burst.record(contacts, finished()), None);
        assert_eq!(burst.take_if_idle(t + QUIET + COOLDOWN), Err(contacts + QUIET));
        assert_eq!(burst.take_if_idle(contacts + QUIET), Ok(finished()));
        // A zero-change or failed sync still has response buffers to release.
        let later = contacts + COOLDOWN * 2;
        assert_eq!(burst.record(later, finished()), Some(later + QUIET));
        assert_eq!(burst.take_if_idle(later + QUIET), Ok(finished()));
    }

    #[test]
    fn browsing_alone_trims_once_after_the_last_preview() {
        let mut burst = Burst::default();
        let t = Instant::now();
        assert_eq!(burst.record(t, browsing()), Some(t + QUIET));
        assert_eq!(burst.record(t + QUIET / 2, browsing()), None);
        let later = t + QUIET + QUIET / 2;
        assert_eq!(burst.take_if_idle(t + QUIET), Err(later));
        assert_eq!(burst.take_if_idle(later), Ok(browsing()));
        assert_eq!(burst.record(later, downloads(1, 1)), None);
    }

    #[test]
    fn downloads_and_browsing_share_quiet_period_and_cooldown() {
        let mut burst = Burst::default();
        let t = Instant::now();
        let first = burst.record(t, downloads(MIN_MESSAGES, 1)).unwrap();
        assert_eq!(burst.record(first - QUIET / 2, browsing()), None);
        let later = burst.take_if_idle(first).unwrap_err();
        assert_eq!(later, first + QUIET / 2);
        assert_eq!(
            burst.take_if_idle(later),
            Ok(Work {
                browsed: true,
                ..downloads(MIN_MESSAGES, 1)
            })
        );
        let cooldown = later + COOLDOWN;
        assert_eq!(burst.record(later, browsing()), Some(cooldown));
        assert_eq!(burst.record(cooldown - QUIET / 2, downloads(1, 1)), None);
        assert_eq!(burst.take_if_idle(cooldown), Err(cooldown + QUIET / 2));
        assert_eq!(
            burst.take_if_idle(cooldown + QUIET / 2),
            Ok(Work {
                browsed: true,
                ..downloads(1, 1)
            })
        );
    }

    #[test]
    fn closing_composers_shares_browsing_and_download_cooldown() {
        let mut burst = Burst::default();
        let t = Instant::now();
        let closed = || Work { composer_closed: true, ..Work::default() };
        assert_eq!(burst.record(t, closed()), Some(t + QUIET));
        // Closing another editor moves the same timer; it does not trim inline.
        assert_eq!(burst.record(t + QUIET / 2, closed()), None);
        let later = t + QUIET + QUIET / 2;
        assert_eq!(burst.take_if_idle(t + QUIET), Err(later));
        assert_eq!(burst.take_if_idle(later), Ok(closed()));
        assert_eq!(burst.record(later, browsing()), Some(later + COOLDOWN));
        assert_eq!(burst.record(later + COOLDOWN - QUIET / 2, closed()), None);
        assert_eq!(burst.record(later + COOLDOWN, downloads(1, 1)), None);
        assert_eq!(burst.take_if_idle(later + COOLDOWN), Err(later + COOLDOWN + QUIET));
        assert_eq!(burst.take_if_idle(later + COOLDOWN + QUIET), Ok(Work {
            browsed: true, composer_closed: true, ..downloads(1, 1)
        }));
    }

}
