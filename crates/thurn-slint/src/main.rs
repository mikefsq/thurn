//! Slint desktop front end. thurn-app holds the state, thurn-slint-ui the screens.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// An area left out of a build leaves its helpers unused.
#![cfg_attr(not(all(feature = "mail", feature = "compose", feature = "calendar", feature = "tasks",
    feature = "contacts", feature = "settings", feature = "tools")), allow(dead_code, unused_imports, unused_variables))]

mod addresses;
mod app_ui;
#[cfg(all(target_os = "linux", feature = "mail"))]
mod benchmark;
mod calls;
mod clipboard;
mod commands;
mod files;
mod gui;
mod prepare;
mod print;
mod shared_files;
mod startup;
mod system;
mod vault;
mod windows;
mod latency;
#[cfg(feature = "blitz")]
mod renderer;
#[cfg(test)]
mod testing;

#[cfg(feature = "mail")]
mod mail;
#[cfg(feature = "compose")]
mod compose;
#[cfg(feature = "calendar")]
mod calendar;
#[cfg(feature = "tasks")]
mod tasks;
#[cfg(feature = "contacts")]
mod contacts;
#[cfg(feature = "settings")]
mod settings;
// The signature editor in settings uses the same editor.
#[cfg(any(feature = "compose", feature = "settings"))]
#[path = "compose/rich_doc.rs"]
mod rich_doc;
#[cfg(any(feature = "compose", feature = "settings"))]
#[path = "compose/rich_view.rs"]
mod rich_view;
#[cfg(any(feature = "compose", feature = "settings"))]
#[path = "compose/rich_editor.rs"]
mod rich_editor;
#[cfg(any(feature = "compose", feature = "settings"))]
mod spell;
#[cfg(feature = "tools")]
mod tools;

use gui::Gui;
pub(crate) use thurn_slint_ui as ui;

fn main() -> std::process::ExitCode {
    #[cfg(feature = "blitz")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--blitz-worker")) {
        return if thurn_blitz::run().is_ok() { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE };
    }
    startup::run()
}
