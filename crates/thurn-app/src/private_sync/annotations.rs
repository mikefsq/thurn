//! Portable mailbox identities and local-only mail metadata.
use super::Records;
use crate::{
    compose::Priority,
    config::Config,
    store::{FlagColor, Mark, Store},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Mailboxes(pub BTreeMap<String, String>);

impl Mailboxes {
    pub fn new(db: &Store, cfg: &Config) -> Result<Self> {
        let bindings = super::mapping::Bindings::current(db, cfg)?;
        let mut map = BTreeMap::new();
        for a in cfg.mail_accounts() {
            let Some(id) = bindings.mail(a)? else {
                continue;
            };
            ensure!(
                map.insert(id, a.name.clone()).is_none(),
                "Ambiguous private sync mail account"
            );
        }
        Ok(Self(map))
    }

    pub fn load(&self, db: &Store, out: &mut Records) -> Result<()> {
        for (scope, account) in &self.0 {
            for mark in db.portable_marks(account)? {
                if let Some(c) = mark.color {
                    out.insert(format!("color/{scope}/{}", mark.message), c.into());
                }
                if let Some(p) = mark.priority {
                    out.insert(format!("priority/{scope}/{}", mark.message), p.into());
                }
            }
        }
        for (kind, list) in ["vip", "blocked", "mute"]
            .into_iter()
            .zip(db.private_mail_lists()?)
        {
            for id in list {
                out.insert(format!("{kind}/{id}"), true.into());
            }
        }
        Ok(())
    }

    pub fn available(&self, key: &str) -> bool {
        match key.split_once('/') {
            Some(("vip" | "blocked" | "mute", id)) => !id.is_empty(),
            Some(("color" | "priority", rest)) => rest
                .split_once('/')
                .is_some_and(|(scope, id)| self.0.contains_key(scope) && !id.is_empty()),
            _ => false,
        }
    }

    pub fn apply(&self, db: &Store, key: &str, value: Option<&Value>) -> Result<()> {
        let (kind, rest) = key.split_once('/').context("Invalid mail annotation")?;
        match kind {
            "vip" => db.set_vip(rest, value.is_some()),
            "blocked" => db.set_blocked(rest, value.is_some()),
            "mute" => db.set_muted(&[rest.into()], value.is_some()),
            "color" | "priority" => {
                let (scope, id) = rest.split_once('/').context("Missing mailbox")?;
                let mark = if kind == "color" {
                    Mark::Flag(
                        value
                            .map(|v| {
                                v.as_str()
                                    .and_then(FlagColor::named)
                                    .context("Invalid flag color")
                            })
                            .transpose()?,
                    )
                } else {
                    Mark::Priority(
                        value
                            .map(|v| match v.as_i64() {
                                Some(-1) => Ok(Priority::Low),
                                Some(0) => Ok(Priority::Normal),
                                Some(1) => Ok(Priority::High),
                                _ => anyhow::bail!("Invalid priority"),
                            })
                            .transpose()?,
                    )
                };
                db.restore_mark(&self.0[scope], id, mark)
            }
            _ => anyhow::bail!("Unknown annotation"),
        }
    }
}
