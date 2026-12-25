//! What the mail program does, without a windowing toolkit. Desktop and
//! terminal front ends show this state and forward user input to it.
pub mod accounts;
pub mod activity;
mod app;
pub mod config;
mod coordination;
pub mod diagnostics;
pub mod engine;
#[cfg(test)]
mod headless;
pub mod events;
pub mod export;
pub mod jobs;
pub mod keys;
pub mod logging;
pub mod mailbox;
pub mod oauth;
pub mod outgoing;
pub mod people;
pub mod pim;
pub mod profile;
pub mod private_sync;
pub mod reader;
pub mod refresh;
pub mod reminders;
pub mod runtime;
pub mod settings;
pub mod sidebar;
pub mod stored_files;
pub mod tasks;
pub mod search;
pub mod ui_state;

pub use app::{App, Ui};

use thurn_auth::{secrets, tls::ensure_crypto};
use thurn_base::{Paths, expand_home, format_local, platform, save_ui_state};
#[cfg(test)]
use thurn_base::maildir;
use thurn_mail::{actions, checks, compose, crypto, filters, graph_inbox, jmap, send, sharing, sync};
use thurn_net::{dav_client, imap};
use thurn_pim::{SyncOutcome, addressbook, calendar, jmap_calendar, jmap_contacts};
use thurn_store::{attachments, contacts, folder_tree, store, threads};
mod graph { pub use thurn_net::graph as client; }
