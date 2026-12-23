pub mod accounts;

/// Build metadata: version, Git revision, nearest tag, branch, and build date.
/// Revision has +changes only when packaging pass THURN_GIT_HASH with it.
pub mod build {
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");
    pub const HASH: &str = env!("THURN_GIT_HASH");
    pub const TAG: &str = env!("THURN_GIT_TAG");
    pub const BRANCH: &str = env!("THURN_GIT_BRANCH");
    pub const DATE: &str = env!("THURN_BUILD_DATE");

    pub fn version(program: &str) -> String {
        format!("{program} {VERSION}\n  commit  {HASH}\n  tag     {TAG}\n  branch  {BRANCH}\n  built   {DATE}")
    }

    pub fn describe() -> String {
        format!("{VERSION} ({HASH}, tag {TAG}, branch {BRANCH}, built {DATE})")
    }
}
pub mod addressbook;
mod dav_sync;
pub use dav_sync::SyncOutcome;
pub mod actions;
pub mod attachments;
pub mod calendar;
pub mod calendar_activity;
pub mod compose;
pub mod checks;
pub mod config;
pub mod contacts;
pub mod filters;
pub mod folder_tree;
pub mod graph_calendar;
pub mod graph { pub use thurn_net::graph as client; }
pub mod graph_mail;
mod graph_inbox;
pub mod logging;
pub mod crypto;
pub mod invite;
pub mod jmap;
mod jmap_contacts;
mod jmap_calendar;
pub mod oauth;
pub mod partial;
mod model;
pub mod rules;
pub mod search;
pub mod sharing;
pub mod send;
pub mod store;
pub mod sync;
pub mod threads;
pub use thurn_base::{
    Paths, PrivateText, configure_allocator, configured_command, env, expand_home, format_local, ids, maildir, save_ui_state,
    terminal_text, visible_text,
};
use thurn_base::platform;
pub use thurn_auth::{secrets, tls::ensure_crypto};
pub use thurn_net::{dav_client, graph_contacts, imap};
use thurn_net::redirect::secure_redirects;
#[cfg(all(test, unix))]
use thurn_base::write_script;
