//! Jobs that report back to widgets. Capture weak owners for disposable views.
//! Committed edits must finish.
use gtk::glib;
pub(crate) use thurn_app::jobs::{Serial, reply, work};
use thurn_app::jobs::{result, start};
#[cfg(test)]
use std::{cell::RefCell, rc::Rc};

pub(crate) fn run<T: Send + 'static>(
    name: &'static str, task: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) -> glib::JoinHandle<()> {
    glib::spawn_future_local(async move { done(work(name, task).await.and_then(|r| r)); })
}

// The GTK task owns the receiver. On cancellation even a producer blocked
// on a full channel wakes up. Drain progress before reporting completion.
pub(crate) fn run_streaming<P: Send + 'static, T: Send + 'static>(
    name: &'static str, capacity: usize,
    job: impl FnOnce(async_channel::Sender<P>) -> Result<T, String> + Send + 'static,
    mut progress: impl FnMut(P) -> bool + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) -> glib::JoinHandle<()> {
    let (tx, rx) = async_channel::bounded(capacity);
    glib::spawn_future_local(async move {
        // Keep both receivers in this task. A detached local future could outlive
        // its GTK context and be finalized by the worker during shutdown.
        let finished = match start(name, move || job(tx)) {
            Ok(rx) => rx,
            Err(e) => return done(Err(e)),
        };
        while let Ok(p) = rx.recv().await {
            if !progress(p) { return; }
            glib::timeout_future(std::time::Duration::ZERO).await;
        }
        done(result(finished).await.and_then(|r| r));
    })
}

#[test]
fn streaming_drains_before_completion_and_stops_when_closed() {
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| ctx.block_on(async {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let data = seen.clone();
        let check = seen.clone();
        run_streaming("bounded", 1, |tx| {
            for n in 0..8 { tx.send_blocking(n).unwrap(); }
            Ok(())
        }, move |n| { data.borrow_mut().push(n); true }, move |r| {
            r.unwrap();
            assert_eq!(*check.borrow(), (0..8).collect::<Vec<_>>());
        }).await.unwrap();
        let (done, rx) = async_channel::bounded(1);
        run_streaming("cancel", 1, move |tx| {
            while tx.send_blocking(()).is_ok() {}
            done.send_blocking(()).unwrap();
            Ok(())
        }, |_| false, |_| panic!("cancelled")).await.unwrap();
        rx.recv().await.unwrap();
    })).unwrap();
}

#[test]
fn dropped_owner_discards_completion() {
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| ctx.block_on(async {
        let owner = Rc::new(());
        let weak = Rc::downgrade(&owner);
        let (send, recv) = std::sync::mpsc::channel();
        let task = run("closed", move || recv.recv().map_err(|e| e.to_string()), move |result| {
            assert_eq!(result, Ok(42));
            assert!(weak.upgrade().is_none());
        });
        drop(owner);
        send.send(42).unwrap();
        task.await.unwrap();
    })).unwrap();
}

#[test]
fn cancelled_job_releases_the_result() {
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| ctx.block_on(async {
        let (started, ready) = async_channel::bounded(1);
        let (send, recv) = std::sync::mpsc::channel();
        let (release, released) = async_channel::bounded::<()>(1);
        let task = run("cancel", move || {
            started.send_blocking(()).unwrap();
            recv.recv().unwrap();
            Ok(release)
        }, |_| panic!("cancelled callback"));
        ready.recv().await.unwrap();
        task.abort();
        drop(task);
        send.send(()).unwrap();
        assert!(released.recv().await.is_err());
    })).unwrap();
}
