use super::*;

fn validate_dav(url: Option<&str>, origins: &[String]) -> Result<()> {
    if let Some(url) = url {
        thurn_dav::AllowedOrigins::new(&thurn_dav::server_url(url)?, origins)?;
    } else {
        // Provider presets always start on HTTPS.
        for origin in origins {
            thurn_dav::approved_origin(origin)?;
            anyhow::ensure!(reqwest::Url::parse(origin)?.scheme() == "https", "Use HTTPS for additional DAV servers");
        }
    }
    Ok(())
}

impl Config {
    /// Reject insecure endpoints before publishing new or edited settings.
    pub fn validate(cfg: &Config) -> Result<()> {
        Self::validate_structure(cfg)?;
        cfg.validate_transports(None)
    }

    // Let users correct multiple legacy accounts one at a time. Never
    // grandfather a new or changed account, including a restored backup.
    pub(crate) fn validate_transports(&self, previous: Option<&Config>) -> Result<()> {
        for a in &self.accounts {
            if previous.is_some_and(|old| old.accounts.contains(a)) { continue; }
            anyhow::ensure!(crate::oauth::store_key::safe(&a.name), "Invalid account storage key");
            if let Some(im) = &a.imap {
                im.security.connect_host(&im.host, "IMAP").with_context(|| a.label().to_owned())?;
            }
            if let Some(smtp) = &a.smtp {
                smtp.security.connect_host(&smtp.host, "SMTP").with_context(|| a.label().to_owned())?;
            }
            if let Some(jmap) = &a.jmap {
                crate::jmap::server_url(&jmap.url).with_context(|| format!("{} JMAP", a.label()))?;
            }
            for (service, dav) in [("CardDAV", &a.dav), ("CalDAV", &a.cal)] {
                if let Some(dav) = dav {
                    validate_dav(dav.url.as_deref(), &dav.allowed_origins)
                        .with_context(|| format!("{} {service}", a.label()))?;
                }
            }
        }
        for d in &self.dav {
            if previous.is_some_and(|old| old.dav.contains(d)) { continue; }
            anyhow::ensure!(crate::oauth::store_key::safe(&d.name), "Invalid account storage key");
            validate_dav(Some(&d.url), &d.allowed_origins).with_context(|| format!("DAV account {}", d.name))?;
        }
        for s in &self.subscriptions {
            if previous.is_some_and(|old| old.subscriptions.contains(s)) { continue; }
            crate::calendar::checked_feed_url(&s.url).with_context(|| format!("Calendar feed {}", s.name))?;
        }
        Ok(())
    }

    pub(crate) fn validate_structure(cfg: &Config) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        for key in cfg.accounts.iter().map(|a| &a.name).chain(cfg.dav.iter().map(|d| &d.name)) {
            #[cfg(windows)]
            crate::maildir::validate_name(key)?;
            // Match the credential store's platform folding. Preserve distinct
            // Unix keys on case-sensitive systems and old names when reading.
            let folded = if cfg!(any(windows, target_os = "macos")) { key.to_lowercase() } else { key.clone() };
            anyhow::ensure!(keys.insert(folded), "Account storage keys collide");
        }
        for a in &cfg.accounts {
            if let Some(leaf) = &a.maildir_name { crate::maildir::validate_name(leaf)?; }
            anyhow::ensure!(!a.mail_archived || !a.mail_enabled,
                "Mail was archived for {}. Add a new account to sync mail again.", a.label());
            crate::dav_client::validate_oauth(cfg, a)?;
            if let Some(cal) = &a.cal && let Some(name) = cal.mail_accounts.iter().find(|n| cfg.account(n).is_err()) {
                bail!("account {}: calendar invitation source {name:?} is not a configured mail account", a.name);
            }
            if a.dav.as_ref().is_some_and(|dav| !dav.mail_accounts.is_empty()) {
                bail!("account {}: mail_accounts belongs in calendar settings", a.name);
            }
            if [a.imap.is_some(), a.jmap.is_some(), a.receives_graph()].into_iter().filter(|v| *v).count() != 1 {
                bail!("account {}: configure exactly one incoming mail protocol (IMAP, JMAP or Microsoft Graph)", a.name);
            }
            anyhow::ensure!(!a.receives_graph() || a.is_microsoft(), "Graph mail requires Microsoft OAuth");
            if a.jmap_contacts() {
                anyhow::ensure!(a.jmap_base().is_some() && a.dav.as_ref().is_some_and(|d| d.url.is_none()), "JMAP contacts require JMAP mail or Fastmail OAuth, and a separate CardDAV URL cannot be set");
            }
            if a.jmap_calendars() {
                anyhow::ensure!(a.jmap_base().is_some() && a.cal.as_ref().is_some_and(|c| c.url.is_none()), "JMAP calendars require JMAP mail or Fastmail OAuth, and cannot use a CalDAV URL");
            }
            a.check_oauth_mail()?;
            anyhow::ensure!(a.oauth_provider().is_none_or(|p| p == Provider::Google) || a.mail_oauth().is_some(),
                "account {}: mail_password is for Google accounts", a.name);
            if a.identities.is_empty() {
                bail!("account {}: add at least one [[account.identity]] with an address", a.name);
            }
            if let Some(id) = a.identities.iter().find(|id| !id.address.contains('@')) {
                bail!("account {}: identity {:?} is not an email address", a.name, id.address);
            }
            for id in &a.identities {
                if let Some(n) = &id.use_signature
                    && !cfg.signatures.iter().any(|s| &s.name == n)
                {
                    bail!("account {}: identity {} uses signature {n:?}, which isn't a [[signature]]", a.name, id.address);
                }
            }
        }
        for r in &cfg.rules {
            if crate::search::parse(&r.when).with_context(|| format!("rule {:?}", r.name))?.is_empty() {
                bail!("rule {:?}: say which mail it's for (when = \"from:…\")", r.name);
            }
            if let Some(a) = &r.account
                && !cfg.accounts.iter().any(|x| &x.name == a)
            {
                bail!("rule {:?}: no account {a:?}", r.name);
            }
            if r.trash && r.move_to.as_ref().is_some_and(|m| !m.is_empty()) {
                bail!("rule {:?}: move or trash, not both", r.name);
            }
        }
        let mut names = std::collections::HashMap::new();
        let mut ids = std::collections::HashSet::new();
        for (key, label) in cfg.account_labels() {
            anyhow::ensure!(key != LOCAL_PIM, "Reserved local storage key");
            anyhow::ensure!(!key.trim().is_empty() && !key.chars().any(char::is_control), "Invalid account key");
            anyhow::ensure!(!label.trim().is_empty() && !label.chars().any(char::is_control), "Enter an account display name");
            let id = account_id(key);
            anyhow::ensure!(ids.insert(id), "Duplicate account ID {id}");
            let id_text = id.to_string();
            for n in [key, label, id_text.as_str()] {
                if let Some(other) = names.insert(n.to_owned(), key) && other != key {
                    bail!("two accounts are named {n:?}");
                }
            }
        }
        for (i, local) in cfg.local.iter().enumerate() {
            anyhow::ensure!(!local.name.trim().is_empty() && !local.name.contains('/') && !local.name.chars().any(char::is_control), "invalid local mailbox name");
            anyhow::ensure!(local.path.is_absolute(), "choose an absolute Maildir path");
            anyhow::ensure!(!cfg.local[..i].iter().any(|other| other.path.starts_with(&local.path) || local.path.starts_with(&other.path)), "local mailbox paths overlap");
        }
        for d in &cfg.dav {
            if d.url.trim().is_empty() {
                bail!("account {}: set its server address", d.name);
            }
            if let Some(source) = &d.oauth_account {
                let kind = if d.kind == DavKind::Caldav { thurn_dav::Kind::Calendars } else { thurn_dav::Kind::Contacts };
                crate::dav_client::check_bearer(cfg.account(source)?, &d.url, &d.settings(), kind)?;
            }
            if let Some(m) = &d.mail_accounts {
                if d.kind != DavKind::Caldav && !m.is_empty() {
                    bail!("account {}: mail_accounts is for CalDAV accounts", d.name);
                }
                if let Some(o) = m.iter().find(|o| !cfg.accounts.iter().any(|a| &a.name == *o)) {
                    bail!("account {}: mail_accounts {o:?} is not a mail account", d.name);
                }
            }
        }
        Ok(())
    }

    /// Whether invitations received by mail account `mail_account` may go
    /// into its own calendars or a calendar account that lists it as an invitation source.
    pub fn calendar_usable_for(&self, mail_account: &str, cal_account: &str) -> bool {
        if cal_account == LOCAL_PIM && self.account(mail_account).is_ok_and(|a| a.mail_enabled) { return true; }
        if cal_account == mail_account {
            return true;
        }
        if let Ok(a) = self.account(cal_account) {
            return a.cal.as_ref().is_some_and(|cal| cal.mail_accounts.iter().any(|name| name == mail_account));
        }
        let Some(d) = self.dav.iter().find(|d| d.name == cal_account && d.kind == DavKind::Caldav) else { return false };
        match &d.mail_accounts {
            Some(m) => m.iter().any(|a| a == mail_account),
            None => self.account(mail_account).is_ok_and(|a| {
                let user = d.user.trim();
                a.identities.iter().any(|id| !id.address.contains('*') && id.address.trim().eq_ignore_ascii_case(user))
            }),
        }
    }
}
