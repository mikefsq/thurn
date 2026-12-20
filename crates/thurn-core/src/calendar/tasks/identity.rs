//! Stable keys for existing collections, independent of display labels and
//! SQLite row numbers. See docs/task-service.md for persistent move mappings.
use super::*;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskListId {
    scope: Uuid,
    pub id: Uuid,
}

impl TaskListId {
    pub(crate) fn scoped_key(self,key:Uuid)->Uuid{ Uuid::new_v5(&self.scope,key.as_bytes()) }

    pub fn new(account: &str, service: &str, remote_account: &str, list: &str) -> Self {
        let account = crate::config::account_id(account);
        let service = Uuid::new_v5(&account, service.as_bytes());
        let scope = Uuid::new_v5(&service, remote_account.as_bytes());
        Self { scope, id: Uuid::new_v5(&scope, list.as_bytes()) }
    }
}

/// One current provider address. The revision belongs to the snapshot, not
/// the address. For DAV the resource URL is the provider object ID.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskBinding {
    pub id: Uuid,
    pub list: TaskListId,
    pub provider_id: String,
    pub uid: String,
    pub recurrence_id: Option<Prop>,
}

impl TaskBinding {
    pub(super) fn from_component(list: TaskListId, url: &str, task: &Component) -> Self {
        let uid = task.text("UID");
        // A local move retains the binding in the storage address. The
        // address is never derived from an imported VTODO property.
        let mut id = url.strip_prefix("local-task:").and_then(|key|key.parse::<Uuid>().ok())
            .unwrap_or_else(||Uuid::new_v5(&list.id, uid.as_bytes()));
        let recurrence_id = task.get("RECURRENCE-ID").cloned();
        if let Some(r) = &recurrence_id {
            id = Uuid::new_v5(&id, r.param("TZID").unwrap_or_default().as_bytes());
            id = Uuid::new_v5(&id, r.value.as_bytes());
        }
        Self { id, list, provider_id: url.into(), uid, recurrence_id }
    }

    pub(super) fn in_object(list: TaskListId, o: &Object, t: &Component) -> Self {
        let mut binding = Self::from_component(list, &o.url, t);
        if let Some((uid, id)) = &o.task_key && *uid == binding.uid && binding.recurrence_id.is_none() {
            binding.id = *id;
        }
        binding
    }

    /// Only for a confirmed move. A cross-account transfer is a new task.
    pub fn moved(&self, list: TaskListId, provider_id: String) -> Result<Self> {
        anyhow::ensure!(self.list.scope == list.scope, "Cannot rebind a task across accounts or services");
        Ok(Self { list, provider_id, ..self.clone() })
    }
}

impl Calendar {
    pub fn task_list_id(&self) -> TaskListId {
        let service = match self.details.service {
            _ if self.is_local() => "local",
            Service::CalDav | Service::Unknown => "caldav",
            Service::Feed => "feed",
            Service::Jmap => "jmap",
            Service::Graph => "graph",
            Service::GoogleTasks => "google-tasks", Service::GraphTasks => "graph-tasks", Service::JmapTasks => "jmap-tasks",
            Service::Local => "local",
        };
        TaskListId::new(&self.account, service, self.details.remote_account.as_deref().unwrap_or_default(), &self.url)
    }

    /// Resolve a JMAP calendar's calDavUrl against already discovered DAV
    /// collections. This is an identity match only, never a connection target.
    pub fn shared_task_list(&self, caldav_url: &str, discovered: &[Calendar]) -> Option<TaskListId> {
        if self.details.service != Service::Jmap || caldav_url.is_empty() {
            return None;
        }
        let mut matches = discovered.iter().filter(|c| c.account == self.account
            && c.details.service == Service::CalDav && c.has_tasks() && c.has_events()
            && c.details.remote_account.as_ref().is_none_or(|id| Some(id) == self.details.remote_account.as_ref())
            && c.url.strip_suffix('/').unwrap_or(&c.url) == caldav_url.strip_suffix('/').unwrap_or(caldav_url));
        let list = matches.next()?;
        matches.next().is_none().then(|| list.task_list_id())
    }
}
