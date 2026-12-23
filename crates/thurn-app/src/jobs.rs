//! Single-result workers. Busy state belongs to the caller, which receives
//! every outcome on the main thread, including a panic or a worker that could not start.
//! Capture weak owners for disposable views. Committed edits must finish.

pub fn start<T: Send + 'static>(name: &'static str, task: impl FnOnce() -> T + Send + 'static)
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

pub async fn result<T>(rx: async_channel::Receiver<Result<T, String>>) -> Result<T, String> {
    rx.recv().await.map_err(|_| "Worker disconnected".to_owned())?
}

pub async fn work<T: Send + 'static>(name: &'static str, task: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    result(start(name, task)?).await
}

pub async fn reply<T: Send + 'static>(rx: std::sync::mpsc::Receiver<T>) -> Result<T, String> {
    work("reply", move || rx.recv()).await?.map_err(|e| e.to_string())
}

use std::{cell::{Cell, RefCell}, collections::VecDeque, rc::Rc};
type Next<T> = Box<dyn FnOnce(&Rc<T>)>;
pub struct Serial<T> {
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
        crate::runtime::wake();
        let next = self.queue.borrow_mut().pop_front();
        if let Some(next) = next { next(owner); }
    }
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
    futures_executor::block_on(async {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(42).unwrap();
        assert_eq!(reply(rx).await.unwrap(), 42);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        drop(tx);
        assert!(reply(rx).await.is_err());
    });
}

#[test]
fn panics_become_errors() {
    let error = futures_executor::block_on(work("panic", || -> () { panic!("test") })).unwrap_err();
    assert_eq!(error, "Worker interrupted");
}
