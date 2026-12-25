//! Server folder subscriptions and the local subscribed-only view.
pub use crate::actions::ServerFolder;
use crate::{App, Paths, actions, config::Account, jobs, runtime, send::block_on};

pub fn load(account: &Account, paths: &Paths) -> Result<Vec<ServerFolder>, String> {
    block_on(actions::server_folders(account, paths)).map_err(|e| format!("{e:#}"))
}

pub fn locked(folder: &ServerFolder) -> bool {
    folder.name.eq_ignore_ascii_case("INBOX")
}

pub fn changes<'a>(
    rows: impl Iterator<Item = (&'a ServerFolder, bool)>,
) -> Vec<(ServerFolder, bool)> {
    rows.filter(|(folder, on)| !locked(folder) && *on != folder.subscribed)
        .map(|(folder, on)| (folder.clone(), on))
        .collect()
}

impl App {
    pub fn subscribed_only(&self, account: &str) -> bool {
        actions::subscribed_only(&self.store, account)
    }

    /// Persist the local view only once the provider accepts the changes.
    pub fn save_subscriptions(
        &self,
        account: Account,
        changes: Vec<(ServerFolder, bool)>,
        only: bool,
        done: impl FnOnce(bool) + 'static,
    ) {
        let (name, paths, weak) = (account.name.clone(), self.paths.clone(), self.weak.clone());
        runtime::spawn(async move {
            let result = jobs::work("subscribe", move || {
                block_on(actions::set_subscriptions(&account, &paths, &changes))
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            let Some(app) = weak.upgrade() else { return };
            let result = result.and_then(|_| {
                let saved = actions::set_subscribed_only(&app.store, &name, only);
                app.engine.sync_now();
                saved.map_err(|e| format!("Could not save the local folder view. {e:#}"))
            });
            match &result {
                Ok(()) => app.set_status(&format!("{name}: subscriptions saved"), false),
                Err(e) => app.set_status(&format!("subscriptions: {e}"), true),
            }
            done(result.is_ok());
        });
    }
}
