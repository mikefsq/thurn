use super::{Enrollment, Services};
use serde::{Deserialize, Serialize};

/// Additional data always requires explicit consent, including on upgrades.
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Older enrollments took their task selection from the storage account.
    pub task_details: Option<bool>,
    pub annotations: bool,
    pub preferences: bool,
    pub calendar: bool,
    pub visibility: bool,
    pub subscriptions: bool,
    pub links: bool,
    pub local_tasks: bool,
    pub contacts: bool,
    pub automatic: bool,
    pub account_backup: bool,
}

impl Options {
    pub fn any(self) -> bool {
        self.annotations
            || self.preferences
            || self.calendar
            || self.visibility
            || self.subscriptions
            || self.links
            || self.local_tasks
            || self.contacts
    }
}

impl Enrollment {
    pub(super) fn areas(&self, services: Services, database: bool) -> Vec<&'static str> {
        let o = self.extra;
        let tasks = services.calendar && o.task_details.unwrap_or(database && self.tasks);
        [
            ("mail", self.mail && services.mail),
            ("annotations", o.annotations && services.mail),
            ("preferences", o.preferences && services.mail),
            ("contacts", o.contacts && services.contacts),
            // Import new local lists and VTODOs before resolving their references.
            ("local-tasks", tasks && o.local_tasks),
            ("subscriptions", services.calendar && o.subscriptions),
            ("calendar", services.calendar && o.calendar),
            ("visibility", services.calendar && o.visibility),
            ("tasks", tasks),
            ("links", tasks && o.links),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
    }
}

impl super::Selection {
    pub fn task_details(&self, database: bool) -> bool {
        self.extra.task_details.unwrap_or(self.tasks && database)
    }
}
