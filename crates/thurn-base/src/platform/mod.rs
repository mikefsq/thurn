//! Platform-dependent operations shared by the core. Callers own recovery policy.
pub mod filesystem;
pub mod launch;
pub mod permissions;
pub mod random;
#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub mod dpapi;
pub mod quarantine;
