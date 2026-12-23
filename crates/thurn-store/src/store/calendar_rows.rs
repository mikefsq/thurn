//! Cached calendars and the task activity journal.
use super::Store;
use crate::config::LOCAL_PIM;
use crate::model::calendar::{Calendar, SUBSCRIPTIONS, Service};
use anyhow::Result;
use jiff::Timestamp;

pub fn calendars(store: &Store) -> Result<Vec<Calendar>> {
    Ok(store
        .calendars()?
        .into_iter()
        .map(|mut r| {
            match r.account.as_str() {
                LOCAL_PIM => r.details.service = Service::Local,
                SUBSCRIPTIONS => r.details.service = Service::Feed,
                _ => {}
            }
            Calendar { id: r.id, name: if r.account == LOCAL_PIM { r.name } else { display_name(&r.name) }, account: r.account, url: r.url, color: r.color, readonly: r.readonly, delegated: r.delegated,
            details: r.details, visible: r.visible, sync_enabled: r.sync_enabled,
            components: r.components.split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect() }
        })
        .collect())
}

/// Translate placeholder collection names returned by Cyrus on Fastmail.
pub fn display_name(name: &str) -> String {
    match name.strip_prefix("DEFAULT_").and_then(|n| n.strip_suffix("_NAME")) {
        Some("TASK_CALENDAR") | Some("TASKS") => "Tasks".into(),
        Some("CALENDAR") => "Calendar".into(),
        Some(other) if other.chars().all(|c| c.is_ascii_uppercase() || c == '_') => {
            let words = other.to_lowercase().replace('_', " ");
            let mut c = words.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
        _ => name.to_string(),
    }
}

// A bounded journal per account. Keep only stable task IDs, times and verbs.
// Never copy titles or notes into activity, or use it to decide write safety.
pub(crate) const ACTIVITY: &str = "task.activity.v1";

pub(crate) type Log = Vec<(String, i64, String)>;

pub fn task_activity(s: &Store, account: &str) -> Result<Log> {
    Ok(s.state(account, ACTIVITY)?
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default())
}

pub fn record_task_activity(
    s: &Store,
    account: &str,
    changes: impl IntoIterator<Item = (String, &'static str)>,
) -> Result<()> {
    let mut log = task_activity(s, account)?;
    let now = Timestamp::now().as_millisecond();
    log.extend(changes.into_iter().map(|(id, verb)| (id, now, verb.to_string())));
    let keep = log.len().saturating_sub(512);
    s.set_state(account, ACTIVITY, Some(&serde_json::to_string(&log[keep..])?))
}

impl Calendar {
    fn visibility_key(&self) -> String { format!("tasks.hidden.{}", self.task_list_id().id) }

    pub fn tasks_visible(&self, store: &Store) -> Result<bool> {
        Ok(store.state(&self.account, &self.visibility_key())?.is_none())
    }

    pub fn show_tasks(&self, store: &Store, show: bool) -> Result<()> {
        store.set_state(&self.account, &self.visibility_key(), (!show).then_some("1"))
    }
}
