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
pub mod config;
pub mod graph { pub use thurn_net::graph as client; }
pub mod logging;
pub mod oauth;
pub mod search;
pub use thurn_base::{
    Paths, PrivateText, configure_allocator, configured_command, env, expand_home, format_local, ids, maildir, save_ui_state,
    terminal_text, visible_text,
};
use thurn_base::platform;
pub use thurn_pim::{addressbook, calendar, calendar_activity, SyncOutcome, graph_calendar, invite};
use thurn_pim::{jmap_calendar, jmap_contacts};
pub use thurn_mail::{actions, checks, compose, crypto, filters, graph_mail, jmap, rules, send, sharing, sync};
use thurn_mail::graph_inbox;
pub use thurn_store::{attachments, contacts, folder_tree, partial, store, threads};
pub use thurn_auth::{secrets, tls::ensure_crypto};
pub use thurn_net::{dav_client, graph_contacts, imap};
