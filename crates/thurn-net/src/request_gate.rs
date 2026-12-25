//! Share concurrent request slots and provider backoff between clients. No
//! retries here: only the owner of an operation knows if replay is safe.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

#[derive(Clone)]
pub struct Gate(Arc<Budget>);
struct Budget {
    slots: Arc<Semaphore>,
    until: Mutex<Option<Instant>>,
    account: String,
    provider: &'static str,
}
type Key = (&'static str, String, String);

impl Gate {
    pub fn shared(provider: &'static str, account: &str, scope: &str) -> Self {
        static ALL: LazyLock<Mutex<HashMap<Key, Gate>>> = LazyLock::new(Default::default);
        ALL.lock()
            .unwrap()
            .entry((provider, account.into(), scope.into()))
            .or_insert_with(|| {
                Self(Arc::new(Budget {
                    slots: Arc::new(Semaphore::new(4)),
                    until: Mutex::default(),
                    account: account.into(),
                    provider,
                }))
            })
            .clone()
    }
    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        loop {
            let slot = self.0.slots.clone().acquire_owned().await.unwrap();
            let until = *self.0.until.lock().unwrap();
            if let Some(deadline) = until.filter(|t| *t > Instant::now()) {
                drop(slot);
                tokio::time::sleep_until(deadline).await;
                continue;
            }
            crate::sync_stats::record(&self.0.account, self.0.provider, 1, 0, 0, false);
            return slot;
        }
    }
    pub fn defer(&self, delay: Duration) {
        let mut until = self.0.until.lock().unwrap();
        let now = Instant::now();
        let deadline = now
            .checked_add(delay)
            .unwrap_or_else(|| now + Duration::from_secs(86400));
        *until = Some(until.map_or(deadline, |t| t.max(deadline)));
    }
    pub fn observe(&self, response: &reqwest::Response, attempt: u32) {
        let status = response.status().as_u16();
        if matches!(status, 429 | 503) {
            let header = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok());
            let wait = crate::retry::server_delay(header, attempt);
            self.defer(wait);
            log::warn!(account = self.0.account.as_str(); "{} wait: reason=HTTP {status} retry_after={} cooldown_s={}", self.0.provider,header.is_some(),wait.as_secs());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn concurrent_clients_share_backoff_but_other_accounts_continue() {
    let g = Gate::shared("JMAP", "a", "test");
    let start = Instant::now();
    let mut slots = Vec::new();
    for _ in 0..4 {
        slots.push(g.acquire().await);
    }
    let peer = Gate::shared("JMAP", "a", "test");
    let mut waiting = std::pin::pin!(peer.acquire());
    assert!(futures::poll!(&mut waiting).is_pending());
    g.defer(Duration::from_secs(125));
    peer.defer(Duration::from_secs(1));
    drop(slots);
    drop(Gate::shared("JMAP", "b", "test").acquire().await);
    assert_eq!(start.elapsed(), Duration::ZERO);
    drop(waiting.await);
    assert_eq!(start.elapsed(), Duration::from_secs(125));
}
