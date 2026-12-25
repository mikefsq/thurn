//! Outlook counts individual operations, including the requests inside a batch.
//! Keep a mailbox's budget across clients, credential renewals and sync rounds.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

const WINDOW: Duration = Duration::from_secs(600);
const LIMIT: usize = 9_000; // Leave headroom below Outlook's 10,000.
const BACKGROUND: usize = 8_000;
const PARALLEL: usize = 4;

#[derive(Default)]
pub(super) struct Budget {
    pub(super) account: String,
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    recent: VecDeque<(Instant, usize)>,
    used: usize,
    dispatched: u64,
    active: usize,
    foreground: usize,
    cooldown: Option<Instant>,
    next_scan: Option<Instant>,
}

pub(super) fn shared(mailbox: &str, account: &str) -> Arc<Budget> {
    static ALL: LazyLock<Mutex<HashMap<String, Arc<Budget>>>> = LazyLock::new(Default::default);
    ALL.lock()
        .unwrap()
        .entry(mailbox.to_ascii_lowercase())
        .or_insert_with(|| {
            Arc::new(Budget {
                account: account.into(),
                ..Default::default()
            })
        })
        .clone()
}

pub(super) struct Permit {
    budget: Arc<Budget>,
    slots: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.budget.state.lock().unwrap().active -= self.slots;
        self.budget.wake.notify_waiters();
    }
}

// A cancelled foreground request must never strand background work.
struct Waiting<'a>(&'a Budget);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().foreground -= 1;
        self.0.wake.notify_waiters();
    }
}

impl Budget {
    pub(super) fn defer(&self, delay: Duration) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let until = now
            .checked_add(delay)
            .unwrap_or_else(|| now + Duration::from_secs(86400));
        state.cooldown = Some(state.cooldown.map_or(until, |old| old.max(until)));
    }

    pub(super) async fn acquire(self: &Arc<Self>, cost: usize, scan: bool) -> Arc<Permit> {
        let _waiting = (!scan).then(|| {
            self.state.lock().unwrap().foreground += 1;
            Waiting(self)
        });
        let slots = cost.min(PARALLEL);
        let mut logged = false;
        loop {
            let notified = self.wake.notified();
            let deadline = {
                let mut s = self.state.lock().unwrap();
                let now = Instant::now();
                while s.recent.front().is_some_and(|(t, _)| *t + WINDOW <= now) {
                    s.used -= s.recent.pop_front().unwrap().1;
                }
                let limit = if scan { BACKGROUND } else { LIMIT };
                let deadline = if let Some(until) = s.cooldown.filter(|&t| t > now) {
                    Some((until, "server cooldown"))
                } else if s.used + cost > limit {
                    Some((
                        s.recent.front().unwrap().0 + WINDOW,
                        "rolling request limit",
                    ))
                } else if let Some(until) = s.next_scan.filter(|&t| scan && t > now) {
                    Some((until, "background pacing"))
                } else if s.active + slots > PARALLEL || scan && s.foreground > 0 {
                    None
                } else {
                    if scan {
                        // Spread bulk reads over the window rather than bursting then stalling.
                        s.next_scan = Some(now + WINDOW * cost as u32 / BACKGROUND as u32);
                    }
                    s.active += slots;
                    s.recent.push_back((now, cost));
                    s.used += cost;
                    s.dispatched += cost as u64;
                    if s.dispatched % 500 < cost as u64 {
                        log::info!(account = self.account.as_str();
                            "Graph request totals: rolling_10m={} since_start={} background_limit={BACKGROUND} overall_limit={LIMIT}",
                            s.used, s.dispatched);
                    }
                    log::debug!(account = self.account.as_str();
                        "Graph dispatch: operations={cost} rolling_10m={} active={} background={scan}",
                        s.used,
                        s.active
                    );
                    return Arc::new(Permit {
                        budget: self.clone(),
                        slots,
                    });
                };
                if let Some((until, reason)) = deadline
                    && !logged
                    && reason != "background pacing"
                {
                    log::info!(account = self.account.as_str();
                        "Graph waiting: reason={reason} delay_ms={} rolling_10m={}",
                        (until - now).as_millis(),
                        s.used
                    );
                    logged = true;
                }
                deadline
            };
            if let Some((until, _)) = deadline {
                tokio::time::sleep_until(until).await;
            } else {
                notified.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn cooldown_survives_sessions_and_shorter_retries() {
        let start = Instant::now();
        shared("SameMailbox", "fixture").defer(Duration::from_secs(125));
        let b = shared("samemailbox", "fixture");
        b.defer(Duration::from_secs(1));
        drop(shared("other", "fixture").acquire(1, false).await);
        assert_eq!(start.elapsed(), Duration::ZERO);
        drop(b.acquire(1, false).await);
        assert_eq!(start.elapsed(), Duration::from_secs(125));
    }
    #[tokio::test(start_paused = true)]
    async fn batch_cost_and_interactive_reservation() {
        let b = Arc::new(Budget::default());
        let start = Instant::now();
        let batch = b.acquire(20, true).await;
        assert_eq!(b.state.lock().unwrap().active, 4);
        assert_eq!(b.state.lock().unwrap().used, 20);
        let mut click = std::pin::pin!(b.acquire(1, false));
        assert!(futures::poll!(&mut click).is_pending());
        drop(batch);
        drop(click.await);
        assert_eq!(start.elapsed(), Duration::ZERO);
        drop(b.acquire(1, true).await);
        assert_eq!(start.elapsed(), Duration::from_millis(1500));
        for _ in 0..399 {
            drop(b.acquire(20, false).await);
        }
        drop(b.acquire(1, true).await);
        assert_eq!(start.elapsed(), WINDOW);
    }
}
