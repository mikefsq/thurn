use super::{Enrollment, Services};
use serde::{Deserialize, Serialize};

/// Additional data always requires explicit consent, including on upgrades.
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Older enrollments took their task selection from the storage account.
    pub task_details: Option<bool>,
    pub profiles: bool,
    pub annotations: bool,
    pub preferences: bool,
    pub calendar: bool,
    pub visibility: bool,
    pub subscriptions: bool,
    pub links: bool,
    pub local_tasks: bool,
    pub contacts: bool,
}

impl Options {
    /// Include every sync area.
    pub fn all_data() -> Self {
        Self {
            task_details: Some(true),
            profiles: true,
            annotations: true,
            preferences: true,
            calendar: true,
            visibility: true,
            subscriptions: true,
            links: true,
            local_tasks: true,
            contacts: true,
        }
    }

    pub fn any(self) -> bool {
        self.profiles
            || self.annotations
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
            ("profiles", o.profiles),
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

/// Status of a source message link at capture time. The destination list can
/// change before Save, so the form checks the local-list option on each change.
#[derive(Clone, Copy, Default)]
pub enum LinkSharing {
    #[default]
    Device,
    Private {
        local_tasks: bool,
    },
    Unknown,
}

impl LinkSharing {
    pub fn for_message(
        db: &crate::store::Store,
        cfg: &crate::config::Config,
        message: &crate::calendar::MailSource,
    ) -> Self {
        let Some((account, _, _)) = message.portable() else {
            return Self::Device;
        };
        let Ok(selection) = super::selection(db) else {
            return Self::Unknown;
        };
        let Some(s) = selection.filter(|s| s.task_details(true) && s.extra.links) else {
            return Self::Device;
        };
        match super::annotations::Mailboxes::new(db, cfg) {
            Ok(accounts) if accounts.0.values().any(|name| name == account) => Self::Private {
                local_tasks: s.extra.local_tasks,
            },
            Ok(_) => Self::Device,
            Err(_) => Self::Unknown,
        }
    }

    pub fn notice(self, local: bool) -> &'static str {
        match self {
            Self::Unknown => "Check Sync settings for email link sharing.",
            Self::Private { local_tasks } if !local || local_tasks => {
                "Sync includes the email link."
            }
            _ => "The email link stays on this device.",
        }
    }
}

impl super::Selection {
    pub fn task_details(&self, database: bool) -> bool {
        self.extra.task_details.unwrap_or(self.tasks && database)
    }
}
