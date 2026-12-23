//! Main-thread services each front end supplies: its event loop and timers.
use std::{future::Future, pin::Pin, sync::OnceLock, time::Duration};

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

/// No event loop yet means nothing to wake.
pub fn wake() {
    if let Some(runtime) = RUNTIME.get() {
        (runtime.wake)();
    }
}
