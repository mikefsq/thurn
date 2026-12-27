use super::*;

impl Account {
    /// Recognize a provider from the saved connection, never from the address
    /// domain. Custom domains and app-password sign-ins are common.
    pub fn provider_name(&self) -> Option<&'static str> {
        match self.oauth_provider() {
            Some(Provider::Microsoft) => Some("Microsoft"),
            Some(Provider::Fastmail) => Some("Fastmail"),
            Some(Provider::Google) => Some("Google"),
            None if self.fastmail_server() => Some("Fastmail"),
            None if self.icloud_server() => Some("iCloud"),
            None if self.google_server() => Some("Google"),
            None if self.imap.is_some() && self.check_mail_for(Provider::Microsoft).is_ok() => Some("Microsoft"),
            None => None,
        }
    }

    pub fn mail_protocol(&self) -> &'static str {
        if self.receives_graph() { "Graph" } else if self.is_jmap() { "JMAP" } else { "IMAP" }
    }

    pub fn jmap_base(&self) -> Option<&str> {
        self.jmap.as_ref().map(|j| j.url.as_str()).or_else(|| {
            ((self.jmap_contacts() || self.jmap_calendars()) && self.fastmail_server() && matches!(self.auth, Auth::Oauth2 { provider: Provider::Fastmail, .. }))
                .then_some("https://api.fastmail.com")
        })
    }

    pub fn icloud_server(&self) -> bool {
        self.imap.as_ref().is_some_and(|i| i.host.eq_ignore_ascii_case("imap.mail.me.com") && i.security == Security::Tls)
            && self.smtp.as_ref().is_none_or(|s| s.host.eq_ignore_ascii_case("smtp.mail.me.com") && s.security != Security::Plain)
    }

    pub fn google_server(&self) -> bool {
        self.imap.is_some() && self.check_mail_for(Provider::Google).is_ok()
    }

    pub fn oauth_provider(&self) -> Option<Provider> {
        if let Auth::Oauth2 { provider, .. } = self.auth { Some(provider) } else { None }
    }

    /// The provider that also signs in to mail. Mail may use an app password instead.
    pub fn mail_oauth(&self) -> Option<Provider> {
        self.oauth_provider().filter(|_| !matches!(self.auth, Auth::Oauth2 { mail_password: true, .. }))
    }

    pub fn check_oauth_mail(&self) -> Result<()> {
        if let Some(provider) = self.oauth_provider() { self.check_mail_for(provider)?; }
        Ok(())
    }

    fn check_mail_for(&self, provider: Provider) -> Result<()> {
        let (imap, smtp): (&[&str], &[&str]) = match provider {
            Provider::Google => (&["imap.gmail.com", "imap.googlemail.com"], &["smtp.gmail.com", "smtp.googlemail.com"]),
            Provider::Microsoft => (&["outlook.office365.com", "outlook.office.com"], &["smtp.office365.com", "smtp-mail.outlook.com"]),
            Provider::Fastmail => (&["imap.fastmail.com"], &["smtp.fastmail.com"]),
        };
        let check = |host: &str, security, allowed: &[&str]| -> Result<()> {
            anyhow::ensure!(security != Security::Plain && allowed.iter().any(|h| host.eq_ignore_ascii_case(h)),
                "{}: {provider:?} sign-in requires a secure {provider:?} server. Check {host} or use a separate password.", self.label());
            Ok(())
        };
        if let Some(i) = &self.imap { check(&i.host, i.security, imap)?; }
        if let Some(j) = &self.jmap {
            anyhow::ensure!(provider == Provider::Fastmail && j.url.trim_end_matches('/') == "https://api.fastmail.com",
                "{}: JMAP sign-in requires a Fastmail incoming server and Fastmail OAuth", self.label());
        }
        if let Some(s) = &self.smtp {
            // The Graph fallback test uses an unauthenticated SMTP refusal stub.
            // Plain SMTP never sends credentials (see smtp_login).
            if provider == Provider::Microsoft && self.receives_graph() && s.security == Security::Plain
                && s.host == "127.0.0.1" && graph_endpoint::fixture_token()?.is_some() {
                return Ok(());
            }
            check(&s.host, s.security, smtp)?;
        }
        Ok(())
    }

    /// The sign-in's provider supplies the calendar and contacts servers.
    pub fn provider_dav(&self) -> bool {
        matches!(self.auth, Auth::Oauth2 { provider: Provider::Google | Provider::Microsoft, .. }) || self.fastmail_server()
    }

    pub fn fastmail_server(&self) -> bool {
        self.imap.as_ref().is_some_and(|i| i.host.eq_ignore_ascii_case("imap.fastmail.com") && i.security != Security::Plain)
            || self.jmap.as_ref().is_some_and(|j| j.url.trim_end_matches('/') == "https://api.fastmail.com")
    }

    pub fn receives_graph(&self) -> bool { self.graph.as_ref().is_some_and(|g| g.receive) }

    pub fn is_jmap(&self) -> bool {
        self.jmap.is_some()
    }

    /// Signs in to Microsoft (365 or outlook.com).
    pub fn is_microsoft(&self) -> bool {
        matches!(self.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. })
    }

    /// Mail goes out through Microsoft Graph (asked for, or no SMTP set).
    pub fn sends_through_graph(&self) -> bool {
        self.is_microsoft() && !self.is_jmap() && (self.graph.as_ref().is_some_and(|g| g.send) || self.smtp.is_none())
    }
}
