//! Calendars, tasks, invitations and address books, with their server sync.
pub mod addressbook;
pub mod calendar;
pub mod calendar_activity;
mod dav_sync;
pub use dav_sync::SyncOutcome;
pub mod graph_calendar;
pub mod invite;
pub mod jmap_calendar;
pub mod jmap_contacts;
use thurn_auth::oauth;
use thurn_base::{Paths, config, ids, logging, platform};
use thurn_mail::{checks, compose, crypto, filters, jmap, send, sync};
use thurn_net::{dav_client, graph_contacts, redirect::secure_redirects};
use thurn_store::{attachments, model, store};
mod graph { pub use thurn_net::graph as client; }
