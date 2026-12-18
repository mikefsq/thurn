#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::configured_command;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::configured_command;
#[cfg(windows)]
pub(crate) use windows::*;
