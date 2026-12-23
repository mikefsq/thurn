//! Main-thread services each front end supplies: its event loop and timers.
use std::{future::{Future, poll_fn}, pin::{Pin, pin}, sync::OnceLock, task::Poll, time::Duration};

pub type Task = Pin<Box<dyn Future<Output = ()>>>;

pub struct Runtime {
    /// Run a future on the main thread.
    pub spawn: fn(Task),
    pub sleep: fn(Duration) -> Task,
    /// Ask for one App::tick soon. Callable from any thread.
    pub wake: fn(),
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Call once at startup. Later calls keep the first runtime.
pub fn install(runtime: Runtime) {
    let _ = RUNTIME.set(runtime);
}

fn get() -> &'static Runtime {
    RUNTIME.get().expect("runtime::install comes first")
}

pub fn spawn(task: impl Future<Output = ()> + 'static) {
    (get().spawn)(Box::pin(task));
}

pub async fn sleep(delay: Duration) {
    (get().sleep)(delay).await;
}

/// Dropping it cancels the call and frees the front end's timer.
pub struct Timer { _cancel: async_channel::Sender<()> }

pub fn after(delay: Duration, call: impl FnOnce() + 'static) -> Timer {
    let (cancel, cancelled) = async_channel::bounded(1);
    spawn(async move {
        let mut sleep = (get().sleep)(delay);
        let mut cancelled = pin!(cancelled.recv());
        let elapsed = poll_fn(|cx| match cancelled.as_mut().poll(cx) {
            Poll::Ready(_) => Poll::Ready(false),
            Poll::Pending => sleep.as_mut().poll(cx).map(|()| true),
        }).await;
        if elapsed { call(); }
    });
    Timer { _cancel: cancel }
}

/// No event loop yet means nothing to wake.
pub fn wake() {
    if let Some(runtime) = RUNTIME.get() {
        (runtime.wake)();
    }
}

#[test]
fn a_dropped_timer_never_fires() -> anyhow::Result<()> {
    use std::{cell::Cell, rc::Rc};
    let s = crate::headless::Session::new(0)?;
    let fired = Rc::new(Cell::new(0));
    let timer = |ms, n| {
        let fired = fired.clone();
        after(Duration::from_millis(ms), move || fired.set(fired.get() + n))
    };
    drop(timer(5, 1));
    let _kept = timer(30, 10);
    s.wait(|| fired.get() >= 10);
    assert_eq!(fired.get(), 10);
    assert_eq!(Rc::strong_count(&fired), 1, "a cancelled call is dropped");
    Ok(())
}
