//! Mail sync, sending, composing, encryption, filters and rules.
pub mod actions;
pub mod checks;
pub mod compose;
pub mod crypto;
pub mod filters;
pub mod graph_inbox;
pub mod graph_mail;
pub mod jmap;
pub mod rich_doc;
pub mod rules;
pub mod send;
pub mod sharing;
pub mod sync;
use thurn_auth::{oauth, secrets, tls::ensure_crypto};
use thurn_base::{Paths, config, env, expand_home, format_local, ids, logging, maildir, platform, search};
#[cfg(all(test, unix))]
use thurn_base::write_script;
use thurn_net::{imap, redirect::secure_redirects};
use thurn_store::{attachments, contacts, model, partial, store};
mod graph { pub use thurn_net::graph as client; }
