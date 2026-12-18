//! Per-test credential store. Unit tests must never read desktop credentials.
use anyhow::Result;
use std::{cell::RefCell, collections::BTreeMap};
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Entry {
    pub kind: String,
    pub name: String,
}
impl Entry {
    fn new(kind: &str, name: &str) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
        }
    }
}
thread_local! {
    static FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DATA:RefCell<BTreeMap<Entry,(String,bool)>>=const{RefCell::new(BTreeMap::new())};
}
pub(crate) fn fail_next_write() { FAIL.set(true); }
pub(crate) fn credentials_read() -> bool { READ.get() }
pub fn available() -> bool {
    true
}
pub fn contains(kind: &str, name: &str) -> bool {
    READ.set(true);
    DATA.with_borrow(|db| db.contains_key(&Entry::new(kind, name)))
}
pub(crate) fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    READ.set(true);
    Ok(DATA.with_borrow(|db| db.get(&Entry::new(kind, name)).cloned()))
}
pub(crate) fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    anyhow::ensure!(!FAIL.replace(false), "mock credential store unavailable");
    DATA.with_borrow_mut(|db| db.insert(Entry::new(kind, name), (secret.to_string(), legacy)));
    Ok(())
}
pub fn delete(kind: &str, name: &str) -> Result<()> {
    DATA.with_borrow_mut(|db| db.remove(&Entry::new(kind, name)));
    Ok(())
}
pub(crate) fn entries() -> Result<Vec<Entry>> {
    READ.set(true);
    Ok(DATA.with_borrow(|db| db.keys().cloned().collect()))
}
pub(crate) fn delete_entries(items: &[Entry]) -> Result<()> {
    for item in items {
        delete(&item.kind, &item.name)?;
    }
    Ok(())
}
