//! Message list rows, their order, and a bounded cache of header pages.
mod item;
mod paged;
mod prepared;

pub use item::*;
pub use paged::*;
pub use prepared::PreparedRows;

/// Account identity, resolved once per folder. Account labels can contain "/".
#[derive(Clone, PartialEq)]
pub struct Mailbox {
    pub name: String,
    pub account: String,
    pub color: String,
}
pub type Mailboxes = std::collections::HashMap<i64, Mailbox>;
