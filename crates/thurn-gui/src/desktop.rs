//! GTK4 desktop mail window with folder navigation, search, message list, and preview.
//! Uses thurn-core for mail operations and thurn-render for message display.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

include!("main.rs");

fn main() -> glib::ExitCode {
    #[cfg(feature = "blitz")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--blitz-worker")) {
        return blitz::worker();
    }
    startup::run()
}
