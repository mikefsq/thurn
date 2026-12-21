use super::*;
use crate::config::Auth;

/// How a Google account signs in to each service. Google accepts app passwords for mail only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoogleAccess {
    pub app_password: bool,
    pub mail: bool,
    pub calendar: bool,
    pub contacts: bool,
    pub tasks: bool,
}

type Edit = (Vec<String>, Value);

fn edit(path: [&str; 2], value: Value) -> Edit {
    (path.map(str::to_owned).into(), value)
}

impl GoogleAccess {
    pub fn of(acct: &Account) -> Self {
        let oauth = acct.oauth_provider().is_some();
        let on = |d: &Option<crate::config::Dav>| oauth && d.as_ref().is_some_and(|d| d.enabled != Some(false));
        Self {
            app_password: acct.mail_enabled && acct.mail_oauth().is_none(),
            mail: acct.mail_enabled && acct.mail_oauth().is_some(),
            calendar: on(&acct.cal),
            contacts: on(&acct.dav),
            tasks: oauth && acct.tasks_enabled(),
        }
    }

    pub fn oauth(&self) -> bool {
        self.mail || self.calendar || self.contacts || self.tasks
    }

    /// Config changes that select these sign-ins. `mail` is the account's Mail setting after the save.
    /// An account that has used OAuth keeps its registration when no service uses it.
    pub fn edits(&self, acct: &Account, mail: bool) -> Result<Vec<Edit>> {
        anyhow::ensure!(!mail || self.app_password != self.mail,
            "Choose an app password or OAuth for mail, or turn off Mail on the Account tab.");
        let mut edits = vec![];
        let by_password = acct.mail_oauth().is_none();
        let password_only = matches!(acct.auth, Auth::Password { .. });
        if password_only && !self.oauth() { return Ok(edits); }
        if password_only {
            edits.push(edit(["auth", "method"], Value::Str("oauth2".into())));
            edits.push(edit(["auth", "provider"], Value::Str("google".into())));
        }
        // Keep the choice for later while mail is off.
        let app_password = if mail { self.app_password } else { by_password };
        if password_only && app_password || !password_only && app_password != by_password {
            edits.push(edit(["auth", "mail_password"], if app_password { Value::Bool(true) } else { Value::Remove }));
        }
        // Compare with the stored switches. An app-password account may have some that had no effect.
        for (key, dav, now) in [("cal", &acct.cal, self.calendar), ("dav", &acct.dav, self.contacts)] {
            let was = dav.as_ref().is_some_and(|d| d.enabled != Some(false));
            if now != was { edits.push(edit([key, "enabled"], Value::Bool(now))); }
        }
        if self.tasks != acct.tasks_enabled() { edits.push((vec!["tasks_enabled".into()], Value::Bool(self.tasks))); }
        Ok(edits)
    }
}
