//! Settings, platform access, logging and paths shared by every layer.
pub mod config;
pub mod dav;
pub mod flag;
pub mod ids;
pub mod logging;
pub mod maildir;
pub mod origins;
mod paths;
pub mod platform;
pub mod search;
mod text;
pub use paths::*;
pub use platform::launch::configured_command;
pub use text::*;

/// Call once at executable startup, before starting any workers. On glibc,
/// freeing a large MIME buffer can raise the adaptive mmap threshold for
/// subsequent downloads. Each worker can then retain megabytes of freed
/// buffers in its heap. Keep large allocations eligible for direct release.
pub fn configure_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        if std::env::var("GLIBC_TUNABLES").is_ok_and(|s| {
            s.split(':').any(|v| v.starts_with("glibc.malloc."))
        }) {
            return;
        }
        // SAFETY: mallopt takes two integers and is called before threading.
        // Failure leaves the allocator's existing policy in effect.
        if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_none() {
            unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 512 * 1024) };
        }
        // Reuse heaps across short-lived workers instead of retaining a
        // separate high-water mark for each concurrent download or query.
        if std::env::var_os("MALLOC_ARENA_MAX").is_none()
            && std::env::var_os("MALLOC_ARENA_TEST").is_none()
        {
            unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) };
        }
    }
}

/// Write executable test script from child process. Write fd live only in
/// child, so fork in other test thread cannot hold it and exec never gets
/// ETXTBSY.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn write_script(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(body.as_bytes())?;
    let status = child.wait()?;
    if status.success() { Ok(()) } else { Err(std::io::Error::other(format!("write {}: {status}", path.display()))) }
}
