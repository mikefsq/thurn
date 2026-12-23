//! Remote facts are replaced together on discovery. Local display and sync
//! preferences live in separate columns and survive permission changes.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Service {
    #[default]
    Unknown,
    Local,
    Feed,
    CalDav,
    Jmap,
    Graph,
    GoogleTasks, GraphTasks, JmapTasks,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rights {
    pub read: Option<bool>,
    pub free_busy: Option<bool>,
    pub add: Option<bool>,
    pub edit: Option<bool>,
    pub remove: Option<bool>,
    pub properties: Option<bool>,
    pub read_acl: Option<bool>,
    pub share: Option<bool>,
    pub delete: Option<bool>,
    pub create_calendar: Option<bool>,
    pub write_own: Option<bool>,
    pub rsvp: Option<bool>,
    pub private: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Details {
    pub service: Service,
    #[serde(default,skip_serializing_if="std::ops::Not::not")]
    pub task_extensions:bool,
    pub cal_dav_url: Option<String>,
    pub remote_account: Option<String>,
    pub account_label: Option<String>,
    pub primary: Option<bool>,
    pub home: Option<String>,
    pub owner: Option<String>,
    pub owned: Option<bool>,
    pub principal: Option<String>,
    pub default_calendar: Option<bool>,
    pub subscribed: Option<bool>,
    pub server_visible: Option<bool>,
    pub rights: Rights,
    pub component_status: Option<u16>,
    pub owner_status: Option<u16>,
    pub privilege_status: Option<u16>,
    pub home_privilege_status: Option<u16>,
}

impl Details {
    pub(crate) fn dav(col: &thurn_net::dav::Collection) -> Self {
        let d = &col.discovery;
        let failed = d.privileges.status.is_some_and(|s| s != 404);
        let allow = |p| if d.proxy_readonly { Some(false) } else { d.privileges.allows(p) };
        let owned = if col.delegated && d.owned.is_some() { Some(false) } else { d.owned };
        Self {
            service: Service::CalDav,
            home: Some(d.home.clone()),
            owner: d.owner.clone(),
            owned,
            component_status: d.component_status,
            owner_status: d.owner_status,
            privilege_status: d.privileges.status,
            home_privilege_status: d.parent.status,
            rights: Rights {
                read: d.privileges.allows("read"),
                add: allow("bind"),
                edit: allow("write-content"),
                remove: allow("unbind"),
                properties: allow("write-properties"),
                read_acl: d.privileges.allows("read-acl"),
                share: allow("write-acl"),
                create_calendar: d.parent.allows("bind"),
                delete: if !d.direct_child || col.delegated || failed {
                    Some(false)
                } else {
                    d.parent.allows("unbind")
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn access_label(&self) -> String {
        let r = &self.rights;
        let mut labels = Vec::new();
        if r.read == Some(false) {
            labels.push(if r.free_busy == Some(true) { "Free/busy only" } else { "No item access" });
        } else if r.edit == Some(true) && r.add == Some(true) && r.remove == Some(true) {
            labels.push("Add, edit and remove items");
        } else if r.write_own == Some(true) {
            labels.push("Edit own and unowned events");
        } else {
            if r.add == Some(true) {
                labels.push("Add items");
            }
            if r.edit == Some(true) {
                labels.push("Edit items");
            }
            if r.remove == Some(true) {
                labels.push("Remove items");
            }
            if labels.is_empty() {
                labels.push(if r.read == Some(true) && r.edit == Some(false) {
                    "Read only"
                } else {
                    "Item access unknown"
                });
            }
        }
        if r.private == Some(true) {
            labels.push("Personal settings");
        }
        if r.rsvp == Some(true) {
            labels.push("RSVP");
        }
        if r.properties == Some(true) {
            labels.push("Edit properties");
        }
        if r.read_acl == Some(true) {
            labels.push("View permissions");
        }
        if r.share == Some(true) {
            labels.push("Can share");
        }
        if self.default_calendar == Some(true) {
            labels.push("Account default");
        }
        labels.join(" · ")
    }
}

impl Calendar {
    pub(crate) fn active(&self) -> bool {
        self.sync_enabled
            && self.details.subscribed != Some(false)
            && match self.details.service {
                Service::Jmap => self.details.rights.read == Some(true),
                _ => self.details.rights.read != Some(false),
            }
    }

    // DAV servers without ACL support still enforce normal writes themselves.
    // A denied privilege lookup is never treated as missing ACL support.
    pub(crate) fn allowed(&self, permission: Option<bool>) -> bool {
        if self.is_subscription() || !self.active() {
            return false;
        }
        if self.is_local() {
            return true;
        }
        if self.details.privilege_status.is_some_and(|s| s != 404) {
            return false;
        }
        permission.unwrap_or(!self.readonly && matches!(self.details.service, Service::CalDav | Service::Unknown))
    }

    pub fn can_add(&self) -> bool {
        self.allowed(self.details.rights.add)
    }
    pub fn can_edit(&self) -> bool {
        let r = &self.details.rights;
        self.allowed(r.edit) || self.allowed(r.write_own.or(Some(false)))
    }
    pub fn can_update(&self) -> bool {
        self.can_edit()
            || self.allowed(self.details.rights.private.or(Some(false)))
            || self.allowed(self.details.rights.rsvp.or(Some(false)))
    }
    pub fn can_remove(&self) -> bool {
        self.allowed(self.details.rights.remove) || self.allowed(self.details.rights.write_own.or(Some(false)))
    }
    pub fn can_rename(&self) -> bool {
        self.is_subscription() || self.allowed(self.details.rights.properties)
    }
    pub fn can_delete(&self) -> bool {
        self.is_local()
            || (self.active() && !self.delegated
                && self.details.owned == Some(true)
                && self.details.default_calendar != Some(true)
                && (self.details.service == Service::CalDav || self.details.default_calendar == Some(false))
                && self.details.rights.delete == Some(true))
    }
    pub fn display_label(&self) -> String {
        self.remote_label().map(|s| format!("{} · {s}", self.name)).unwrap_or_else(|| self.name.clone())
    }
    pub fn remote_label(&self) -> Option<&str> {
        self.details.account_label.as_deref().filter(|_| self.details.primary == Some(false))
    }
    pub(crate) fn require_add(&self, task: bool) -> Result<()> {
        anyhow::ensure!(self.can_add(), "{} is read only for new items", self.name);
        anyhow::ensure!(
            if task { self.has_tasks() } else { self.has_events() },
            "{} does not support this item type",
            self.name
        );
        Ok(())
    }
}
