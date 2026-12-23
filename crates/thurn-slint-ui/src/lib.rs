//! Generated Slint windows, one crate per area, so areas compile apart and in parallel.
//! Each area has its own copy of Theme and Cmd. Dress every window before showing it.
pub use thurn_slint_ui_dialogs as dialogs;
#[cfg(feature = "mail")]
pub use thurn_slint_ui_mail as mail;
#[cfg(feature = "compose")]
pub use thurn_slint_ui_compose as compose;
#[cfg(feature = "calendar")]
pub use thurn_slint_ui_calendar as calendar;
#[cfg(feature = "tasks")]
pub use thurn_slint_ui_tasks as tasks;
#[cfg(feature = "contacts")]
pub use thurn_slint_ui_contacts as contacts;
#[cfg(feature = "settings")]
pub use thurn_slint_ui_settings as settings;
#[cfg(feature = "tools")]
pub use thurn_slint_ui_tools as tools;

pub use slint;
