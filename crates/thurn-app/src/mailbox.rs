//! Folder and message state behind the mail window.
pub mod bulk;
pub mod changes;
pub mod flagged;
pub mod folders;
pub mod hints;
pub mod list;
pub mod loading;
pub mod marks;
pub mod order;
mod query;
mod rules;
pub mod scans;
pub mod searches;
pub mod subscriptions;
#[cfg(test)]
mod tests;
pub mod transfer;
pub mod unified;
pub mod vip;

use crate::store;
use unified::{INBOX, Unified};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    Unified(Unified),
    Vip(i64),
    Flagged(Option<store::FlagColor>),
    Folder(i64),
}
