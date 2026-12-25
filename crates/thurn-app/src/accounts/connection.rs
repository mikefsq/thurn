//! Resolve the selected account against the saved configuration before starting a worker.
use super::*;
use crate::send::block_on;

pub struct ConnectionTest {
    account: Account,
    dav: bool,
}

impl ConnectionTest {
    pub fn saved(cfg: &Config, name: &str) -> Result<Self> {
        let dav = cfg.dav.iter().any(|d| d.name == name);
        let account = if dav {
            cfg.pim_account(name)?
        } else {
            cfg.account(name)?.clone()
        };
        Ok(Self { account, dav })
    }

    pub fn run(&self, paths: &Paths) -> (String, bool) {
        if self.dav {
            test_dav(&self.account, paths)
        } else {
            test_mail(&self.account, paths)
        }
    }
}

fn test_dav(acct: &Account, paths: &Paths) -> (String, bool) {
    use thurn_net::dav::Kind::{Calendars, Contacts};
    let result = block_on(async {
        let (dav, kind) = match (&acct.dav, &acct.cal) {
            (Some(d), _) => (d, Contacts),
            (_, Some(d)) => (d, Calendars),
            _ => anyhow::bail!("nothing to test"),
        };
        let found = thurn_pim::addressbook::client_for(acct, paths, dav, kind)
            .await?
            .collections(kind)
            .await?;
        Ok(format!(
            "OK: {}",
            found
                .iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    });
    match result {
        Ok(text) => (text, false),
        Err(e) => (format!("{e:#}"), true),
    }
}

fn test_mail(acct: &Account, paths: &Paths) -> (String, bool) {
    let results = block_on(test(acct, paths));
    let failed = results.iter().any(|(_, r)| r.is_err());
    let text: Vec<_> = results
        .into_iter()
        .map(|(what, r)| match r {
            Ok(_) => format!("{what}: OK"),
            Err(e) => format!("{what}: {e:#}"),
        })
        .collect();
    (text.join("   ·   "), failed)
}
