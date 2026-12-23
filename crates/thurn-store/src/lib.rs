//! The local index, Maildir archives and the values they hold.
pub mod attachments;
pub mod contacts;
pub mod folder_tree;
pub mod model;
pub mod partial;
pub mod store;
pub mod threads;
use thurn_auth::oauth;
use thurn_base::{Paths, config, expand_home, ids, maildir, platform, search, terminal_text, visible_text};
