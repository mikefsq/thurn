//! In-memory calendar provider for logic tests.
use super::*;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Fake {
    /// Name of method that returns an error.
    pub(super) fail: &'static str,
    /// Insert finds event already present.
    pub(super) duplicate: bool,
    /// Each call in order, with iCalendar data it was given.
    pub(super) calls: Mutex<Vec<(String, String)>>,
}

impl Fake {
    pub(super) fn ops(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|(op, _)| op.clone()).collect()
    }

    fn call(&self, op: &str, target: &str, data: impl ToString) -> Result<()> {
        self.calls.lock().unwrap().push((format!("{op} {target}"), data.to_string()));
        anyhow::ensure!(op != self.fail, "{op} failed");
        Ok(())
    }
}

impl CalendarBackend for Fake {
    async fn rename_collection(&self, _: &Account, _: &Paths, cal: &Calendar, _: &str, _: &str) -> Result<()> {
        self.call("rename_collection", &cal.name, "")
    }
    async fn delete_collection(&self, _: &Account, _: &Paths, cal: &Calendar, _: bool) -> Result<()> {
        self.call("delete_collection", &cal.name, "")
    }
    async fn remove(&self, _: &Account, _: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
        self.call("remove", &cal.name, &o.ical)
    }
    async fn replace(&self, _: &Account, _: &Paths, cal: &Calendar, _: &Object, root: Component) -> Result<()> {
        self.call("replace", &cal.name, root)
    }
    async fn insert(&self, _: &Account, _: &Paths, cal: &Calendar, root: &mut Component, _: &str) -> Result<Option<String>> {
        self.call("insert", &cal.name, root)?;
        Ok((!self.duplicate).then(|| "new".into()))
    }
    async fn move_within(&self, _: &Account, _: &Account, _: &Paths, _: &Calendar, to: &Calendar, _: &Object, root: &mut Component) -> Result<Option<String>> {
        self.call("move_within", &to.name, root)?;
        Ok(None)
    }
    async fn check_source(&self, _: &Account, _: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
        self.call("check_source", &cal.name, &o.ical)
    }
    async fn create_successor(&self, _: &Account, _: &Paths, cal: &Calendar, _: &Object, _: &Edit, root: &mut Component, _: &str, _: i64) -> Result<()> {
        self.call("create_successor", &cal.name, root)
    }
    async fn update_fields(&self, _: &Account, _: &Paths, o: &Object, _: &Edit) -> Result<()> {
        self.call("update_fields", &o.url, &o.ical)
    }
    async fn set_rule(&self, _: &Account, _: &Paths, o: &Object, _: &str, root: &Component, _: i64) -> Result<()> {
        self.call("set_rule", &o.url, root)
    }
}
