//! A sandboxed renderer with reusable system fonts and one replaceable document.
//! Pipe operations run on background jobs; replacing a document invalidates queued
//! operations from the previous one. OS and protocol limits remain unchanged.
use crate::{Area, Event, Input, Pipes, Reply};
use anyhow::{Result, ensure};
use std::{path::Path, process::Child, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}};

#[derive(Clone)]
pub struct Worker(Arc<Inner>);
struct Inner {
    child: Mutex<Option<Child>>,
    pipes: Mutex<Pipes>,
    generation: AtomicU64,
    stopped: AtomicBool,
}

fn reap(mut child: Child) {
    let _ = child.kill();
    // Never wait for a process on the GUI thread.
    let _ = std::thread::Builder::new().name("renderer-reap".into()).spawn(move || { let _ = child.wait(); });
}
impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(child) = self.child.get_mut().unwrap_or_else(|e| e.into_inner()).take() { reap(child); }
    }
}
impl Worker {
    pub fn launch(binary: &Path) -> Result<Self> {
        let (child, pipes) = Pipes::launch(binary)?;
        Ok(Self(Arc::new(Inner { child: Mutex::new(Some(child)), pipes: Mutex::new(pipes),
            generation: AtomicU64::new(0), stopped: AtomicBool::new(false) })))
    }
    pub fn pid(&self) -> u32 { self.0.child.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, Child::id) }
    pub fn alive(&self) -> bool { !self.0.stopped.load(Ordering::Acquire) }
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
        if let Some(child) = self.0.child.lock().unwrap_or_else(|e| e.into_inner()).take() { reap(child); }
    }
    pub fn session(&self) -> Document {
        Document { worker: self.clone(), generation: self.0.generation.fetch_add(1, Ordering::AcqRel) + 1 }
    }
    fn call<T>(&self, generation: Option<u64>, f: impl FnOnce(&mut Pipes) -> Result<T>) -> Result<T> {
        let mut pipes = self.0.pipes.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(self.alive(), "Renderer stopped");
        if let Some(generation) = generation {
            ensure!(generation == self.0.generation.load(Ordering::Acquire), "Document replaced");
        }
        let result = f(&mut pipes);
        if result.is_err() { self.stop(); }
        result
    }
    pub fn warm(&self) -> Result<()> { self.call(None, Pipes::warm) }
    /// The composer has its own worker; concurrent quotes serialize without
    /// replacing a visible reader or cancelling another composer's request.
    pub fn quote(&self, page: Input) -> Result<String> { self.call(None, |pipes| pipes.quote(page)) }
}

#[derive(Clone)]
pub struct Document { worker: Worker, generation: u64 }
impl Document {
    pub fn pid(&self) -> u32 { self.worker.pid() }
    pub fn initialize(&self, page: Input) -> Result<(bool, Option<crate::TextBody>)> {
        self.worker.call(Some(self.generation), |pipes| pipes.initialize_text(page))
    }
    pub fn transact(&self, area: Area, event: &Event) -> Result<(Reply, Vec<u8>)> {
        self.worker.call(Some(self.generation), |pipes| pipes.transact(area, event))
    }
    pub fn clear(&self) -> Result<()> { self.worker.call(Some(self.generation), Pipes::clear) }
    pub fn stop(&self) { self.worker.stop(); }
}
