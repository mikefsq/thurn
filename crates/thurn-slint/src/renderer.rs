//! Lazily replace failed workers; prewarm ordinary reader/composer workers at startup.
use std::{cell::RefCell, time::Duration};
use thurn_app::{jobs, runtime};
use thurn_blitz::Worker;

#[derive(Default)]
pub struct Cache(RefCell<Option<Worker>>);
impl Cache {
    pub fn get(&self) -> Option<Worker> {
        if let Some(worker) = self.0.borrow().as_ref().filter(|w| w.alive()) { return Some(worker.clone()); }
        #[cfg(not(test))]
        let binary = std::env::current_exe().ok()?;
        #[cfg(test)]
        let binary = std::path::PathBuf::from(std::env::var_os("THURN_TEST_BLITZ_BIN")?);
        let worker = Worker::launch(&binary).ok()?;
        self.0.replace(Some(worker.clone()));
        Some(worker)
    }
    pub fn warm(&self) {
        // Headless tests create many windows without ever using HTML. Their
        // first actual document starts the worker through the same get() path.
        if cfg!(test) { return; }
        let Some(worker) = self.get() else { return };
        runtime::spawn(async move {
            use futures_util::future::{Either, select};
            use std::pin::pin;
            let job = worker.clone();
            if !matches!(select(pin!(jobs::work("fonts", move || job.warm())),
                pin!(runtime::sleep(Duration::from_secs(10)))).await, Either::Left((Ok(Ok(())), _))) {
                worker.stop();
            }
        });
    }
}
