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
    pub fn from_component(list: TaskListId, url: &str, task: &Component) -> Self {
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

    pub fn in_object(list: TaskListId, o: &Object, t: &Component) -> Self {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskProvider { Local, CalDav, Native(Service) }

impl Service {
    pub fn native_tasks(self)->bool { matches!(self,Service::GraphTasks|Service::GoogleTasks|Service::JmapTasks) }
}

impl Calendar {
    pub fn task_provider(&self) -> Option<TaskProvider> {
        let explicit = self.components.iter().any(|c| c.eq_ignore_ascii_case("VTODO"));
        if self.is_local() {
            return explicit.then_some(TaskProvider::Local);
        }
        if self.is_subscription() || self.details.component_status.is_some_and(|s| s != 404) {
            return None;
        }
        match self.details.service {
            s if s.native_tasks() && explicit => Some(TaskProvider::Native(s)),
            Service::CalDav if explicit || (self.components.is_empty() && self.details.component_status == Some(404)) => Some(TaskProvider::CalDav),
            // Older cached collections have no discovery details.
            Service::Unknown if explicit && (self.url.starts_with("https://") || self.url.starts_with("http://")) => Some(TaskProvider::CalDav),
            _ => None,
        }
    }

    pub fn has_tasks(&self) -> bool { self.task_provider().is_some() }
    pub fn can_create_task(&self) -> bool { self.has_tasks() && self.can_add() }
}

pub fn state(t: &Component) -> (bool, bool) {
    let status = |value: &str| t.all("STATUS").any(|p| p.value.trim().eq_ignore_ascii_case(value));
    let cancelled = status("CANCELLED");
    let complete = status("COMPLETED") || t.all("COMPLETED").any(|p| !p.value.trim().is_empty())
        || t.all("PERCENT-COMPLETE").any(|p| p.value.trim().parse::<u8>() == Ok(100));
    (complete && !cancelled, cancelled)
}

pub fn task_parent(t:&Component) -> Option<String> {
    let mut parents = t.props.iter().filter(|p| is_parent(p));
    let key = parents.next()?.text();
    (!key.trim().is_empty() && parents.next().is_none()).then_some(key)
}

pub(crate) fn task_status(t:&Component) -> &'static str {
    match state(t) { (true,_)=>"completed", (_,true)=>"cancelled", _=>"open" }
}

pub fn is_parent(p: &Prop) -> bool {
    p.name.eq_ignore_ascii_case("RELATED-TO") && p.param("RELTYPE").is_none_or(|v| v.eq_ignore_ascii_case("PARENT"))
}

/// Compare two drafts by the fields the provider stores.
pub(crate) type SameFields = fn(Service, &Component, &Component) -> bool;

/// The local snapshot and the server-confirmed revision for a compensating edit.
pub struct TaskHistory {
    pub id: String,
    pub account: String,
    pub list: String,
    pub uid: String,
    pub address: String,
    pub revision: String,
    pub original: Option<String>,
    pub confirmed: Option<String>,
    pub source: Option<String>,
}

impl TaskHistory {
    pub fn action(&self) -> &'static str {
        if self.source.is_some() {
            "move"
        } else if self.original.is_none() {
            "create"
        } else if self.confirmed.is_none() {
            "delete"
        } else {
            "edit"
        }
    }
    pub fn summary(&self) -> String {
        self.confirmed
            .as_ref()
            .or(self.original.as_ref())
            .and_then(|raw| parse_ical(raw))
            .and_then(|r| {
                r.children_named("VTODO")
                    .find(|t| t.text("UID") == self.uid)
                    .map(|t| t.text("SUMMARY"))
            })
            .unwrap_or_else(|| self.uid.clone())
    }
}

/// On lease expiry, compare the refreshed provider snapshot to the base
/// and draft before considering another conditional request.
pub struct TaskOperation {
    pub id: String,
    pub account: String,
    pub list: String,
    pub uid: String,
    pub address: String,
    pub revision: String,
    pub original: Option<String>,
    pub draft: Option<String>,
    pub state: String,
    pub destination: Option<String>,
    pub prerequisite: Option<String>,
    pub retry_at: i64,
    pub receipt: Option<String>,
}

impl TaskOperation {
    pub(crate) fn cancels(&self, c: &Calendar, draft: Option<&str>, same_fields: SameFields) -> bool {
        if draft.is_none() {
            return self.original.is_none();
        }
        // Toggling completion twice leaves local timestamps but no native
        // patch. Cancel that draft instead of queuing an empty PATCH.
        c.details.service.native_tasks()
            && self.original.as_deref().and_then(ical::parse_for_edit)
                .zip(draft.and_then(ical::parse_for_edit))
                .is_some_and(|(base, next)| same_fields(c.details.service, &base, &next))
    }

    // Use a different revision for every draft. Never pass this synthetic
    // revision to a provider or replace the base used for a three-way merge.
    pub fn draft_revision(&self) -> Option<String> {
        let raw = self.draft.as_ref()?;
        (self.state == "pending" && self.destination.is_none() && self.receipt.is_none())
            .then(|| format!("pending:{}:{}", self.action(), crate::ids::digest(raw.as_bytes())))
    }

    pub fn action(&self) -> &'static str {
        if self.destination.is_some() {
            "move"
        } else if self.original.is_none() {
            "create"
        } else if self.draft.is_none() {
            "delete"
        } else {
            "edit"
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TaskCapabilities {
    pub hierarchy: bool,
    pub order: bool,
    pub priority: bool,
    pub start: bool,
    pub timed: bool,
    pub planned: bool,
    pub categories: bool,
    pub reminder: bool,
}

impl Calendar {
    pub fn task_capabilities(&self) -> Option<TaskCapabilities> {
        let provider = self.task_provider()?;
        let local = provider == TaskProvider::Local;
        let portable = matches!(provider, TaskProvider::Local | TaskProvider::CalDav);
        let google = self.details.service == Service::GoogleTasks;
        let graph = self.details.service == Service::GraphTasks;
        let jmap = self.details.service == Service::JmapTasks;
        Some(TaskCapabilities {
            categories: portable || graph,
            reminder: portable || graph,
            hierarchy: portable || google || jmap || (graph && self.details.task_extensions),
            order: portable || google || (graph && self.details.task_extensions),
            priority: portable || jmap,
            start: portable || graph || jmap,
            timed: portable || graph || jmap,
            planned: local || google,
        })
    }
}
