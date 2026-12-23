//! Release background index working sets only after a genuinely idle wait.
use std::future::Future;
use std::time::Duration;

const QUIET: Duration = Duration::from_secs(10);

/// Keep the same wait future alive across trimming. A ready push/manual check,
/// disconnect or poll always wins, including at the quiet-period boundary.
/// The callback runs once per idle period on the connection's owning task.
pub(crate) async fn wait<F: Future>(waiting: F, release: impl FnOnce()) -> F::Output {
    tokio::pin!(waiting);
    tokio::select! {
        biased;
        result = &mut waiting => result,
        _ = tokio::time::sleep(QUIET) => {
            release();
            waiting.await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn early_work_keeps_the_cache_warm() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(wait(rx, move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        tokio::task::yield_now().await;
        tokio::time::advance(QUIET - Duration::from_secs(1)).await;
        tx.send(7).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_release_does_not_consume_or_restart_the_wait() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(wait(rx, move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        tokio::task::yield_now().await;
        tokio::time::advance(QUIET).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!task.is_finished());
        tokio::time::advance(Duration::from_secs(60)).await;
        tx.send(9).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), 9);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_work_wins_at_the_trim_deadline() {
        let mut called = false;
        wait(tokio::time::sleep(QUIET), || called = true).await;
        assert!(!called);
        let (tx, rx) = oneshot::channel::<()>();
        drop(tx);
        assert!(wait(rx, || called = true).await.is_err());
        assert!(!called);
    }
}
