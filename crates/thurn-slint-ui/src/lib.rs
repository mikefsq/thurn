//! Generated Slint windows, one module per area.
//! Each module has its own copy of Theme and Cmd. Dress every window before showing it.
macro_rules! area {
    ($name:ident, $file:literal) => {
        #[allow(clippy::all, unused_imports, dead_code)]
        pub mod $name { include!(concat!(env!("OUT_DIR"), "/", $file)); }
    };
}

area!(dialogs, "dialogs.rs");
#[cfg(feature = "mail")]
area!(mail, "mail.rs");
#[cfg(feature = "compose")]
area!(compose, "compose.rs");
#[cfg(feature = "calendar")]
area!(calendar, "calendar.rs");
#[cfg(feature = "tasks")]
area!(tasks, "tasks.rs");
#[cfg(feature = "contacts")]
area!(contacts, "contacts.rs");
#[cfg(feature = "settings")]
area!(settings, "settings.rs");
#[cfg(feature = "tools")]
area!(tools, "tools.rs");

pub use slint;
