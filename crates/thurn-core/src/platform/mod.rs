//! Platform-dependent operations shared by the core. Callers own recovery policy.
pub(crate) mod filesystem;
pub(crate) mod launch;
pub(crate) mod permissions;
pub(crate) mod random;
pub(crate) mod secret_file;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(windows)]
pub(crate) mod dpapi;
pub(crate) mod quarantine;
