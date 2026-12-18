//! Single-result workers. Busy state belongs to the caller, which receives
//! every outcome on GTK, including a panic or a worker that could not start.
//! Capture weak owners for disposable views. Committed edits must finish.
use gtk::glib;

fn start<T: Send + 'static>(name: &'static str, task: impl FnOnce() -> T + Send + 'static)
    -> Result<async_channel::Receiver<Result<T, String>>, String>
{
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new().name(format!("thurn-{name}")).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task)).map_err(|_| {
            log::error!("{name} worker interrupted");
            "Worker interrupted".to_owned()
        });
        let _ = tx.send_blocking(result);
    }).map_err(|e| e.to_string())?;
    Ok(rx)
}

async fn result<T>(rx: async_channel::Receiver<Result<T, String>>) -> Result<T, String> {
    rx.recv().await.map_err(|_| "Worker disconnected".to_owned())?
}

pub(crate) async fn work<T: Send + 'static>(name: &'static str, task: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    result(start(name, task)?).await
}

pub(crate) fn run<T: Send + 'static>(
    name: &'static str, task: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) -> glib::JoinHandle<()> {
    glib::spawn_future_local(async move { done(work(name, task).await.and_then(|r| r)); })
}

pub(crate) async fn reply<T: Send + 'static>(rx: std::sync::mpsc::Receiver<T>) -> Result<T, String> {
    work("reply", move || rx.recv()).await?.map_err(|e| e.to_string())
}

use std::{cell::{Cell, RefCell}, collections::VecDeque, rc::Rc};
type Next<T> = Box<dyn FnOnce(&Rc<T>)>;
pub(crate) struct Serial<T> {
    busy: Cell<bool>,
    queue: RefCell<VecDeque<Next<T>>>,
}

impl<T> Default for Serial<T> {
    fn default() -> Self { Self { busy: Cell::new(false), queue: RefCell::default() } }
}

impl<T> Serial<T> {
    pub fn busy(&self) -> bool { self.busy.get() }
    pub fn begin_or_queue(&self) -> bool { self.busy.replace(true) }
    pub fn enqueue(&self, next: Next<T>) { self.queue.borrow_mut().push_back(next); }
    pub fn complete(&self, owner: &Rc<T>) {
        self.busy.set(false);
        crate::dispatch::wake();
        let next = self.queue.borrow_mut().pop_front();
        if let Some(next) = next { next(owner); }
    }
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
fn queued_jobs_release_busy_and_replies_handle_disconnect() {
    let jobs = Rc::new(Serial::<Cell<usize>>::default());
    let owner = Rc::new(Cell::new(0));
    assert!(!jobs.begin_or_queue());
    for i in 0..2 {
        let queue = jobs.clone();
        jobs.enqueue(Box::new(move |value| {
            assert!(!queue.begin_or_queue());
            assert_eq!(value.replace(i + 1), i);
        }));
    }
    for i in 0..3 {
        assert!(jobs.busy());
        assert_eq!(owner.get(), i);
        jobs.complete(&owner);
    }
    assert!(!jobs.busy());
    glib::MainContext::new().block_on(async {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(42).unwrap();
        assert_eq!(reply(rx).await.unwrap(), 42);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        drop(tx);
        assert!(reply(rx).await.is_err());
    });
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
fn panics_become_errors() {
    let error = glib::MainContext::new().block_on(work("panic", || -> () { panic!("test") })).unwrap_err();
    assert_eq!(error, "Worker interrupted");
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
