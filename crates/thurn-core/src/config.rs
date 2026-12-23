//! Settings, with the tests that need the layers above them.
pub use thurn_base::config::*;

/// Renderer mode and whether to display the original HTML layout.
pub fn view_choice(view: DefaultView) -> (thurn_render::Choice, bool) {
    match view {
        DefaultView::Clean => (thurn_render::Choice::Html, false),
        DefaultView::Original => (thurn_render::Choice::Html, true),
        DefaultView::Text => (thurn_render::Choice::Auto, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn calendars_and_contacts_need_a_server_address() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let account = |name: &str, host: &str, auth: &str, services: &str| format!(
            "[[account]]\nname='{name}'\n[[account.identity]]\naddress='me@{name}.example'\n[account.imap]\nhost='{host}'\nuser='me'\n[account.auth]\n{auth}\n{services}\n");
        let password = "method='password'\npassword='p'";
        let text = [
            account("generic", "mail.example.org", password, "[account.cal]\nmail_accounts=['generic']\n[account.dav]\nurl='https://dav.example.org/'"),
            account("blank", "mail.example.org", password, "[account.cal]\nurl=' '\n[account.dav]\nenabled=true"),
            account("fastmail", "imap.fastmail.com", password, "[account.cal]\n[account.dav]"),
        ].concat();
        std::fs::write(&path, &text)?;
        let cfg = Config::read(&path)?.unwrap();
        let on = |name: &str| {
            let a = cfg.account(name).unwrap();
            [&a.cal, &a.dav].map(|d| d.as_ref().is_some_and(|d| d.enabled != Some(false)))
        };
        assert_eq!(on("generic"), [false, true], "no calendar address: calendars are off");
        assert_eq!(on("blank"), [false, false]);
        assert_eq!(on("fastmail"), [true, true], "the provider supplies its servers");
        assert!(crate::calendar::accounts(&cfg).iter().all(|a| a.name != "generic" && a.name != "blank"));
        // A connection never derives a server from the address.
        let mut generic = cfg.account("generic")?.clone();
        generic.cal.as_mut().unwrap().enabled = None;
        let paths = crate::Paths { config_file: path.clone(), data_dir: dir.path().join("data") };
        let err = crate::send::block_on(crate::dav_client::client(&generic, &paths, thurn_base::dav::Kind::Calendars)).err().unwrap().to_string();
        assert!(err.contains("enter the CalDAV server address") && !err.contains("generic.example"), "{err}");
        Ok(())
    }

    #[test]
    fn parses_example_account() {
        let cfg: Config = toml::from_str(
            r#"
            [[account]]
            name = "w"
            [[account.identity]]
            address = "me@x.com"
            name = "Me"
            [[account.identity]]
            address = "*@me.anonaddy.me"
            [account.imap]
            host = "outlook.office365.com"
            user = "me@x.com"
            [account.auth]
            method = "oauth2"
            provider = "microsoft"
            client_id = "abc"
            [account.sync]
            bodies = "90d"
            "#,
        )
        .unwrap();
        let a = &cfg.accounts[0];
        assert!(a.validate_keyword("$label1").is_ok());
        assert!(a.validate_keyword("Büro").is_err());
        assert!(a.validate_keyword("a b").is_err());
        assert_eq!(a.imap.as_ref().unwrap().port(), 993);
        assert_eq!(a.sync.bodies, Window::Days(90));
        assert_eq!(a.sync.headers, Window::All);
        assert!(matches!(a.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. }));

        // Preserve the original alias when selecting a reply identity.
        for (addresses, name, email) in [
            (vec!["bob@y.com", "ME@x.com"], Some("Me"), "ME@x.com"),
            (vec!["shop-42@me.anonaddy.me"], None, "shop-42@me.anonaddy.me"),
            (vec!["bob@y.com"], Some("Me"), "me@x.com"),
        ] {
            let delivered = addresses.into_iter().map(String::from).collect::<Vec<_>>();
            let (_, from) = crate::compose::choose_identity(&cfg, &a.name, &delivered).unwrap();
            assert_eq!((from.name.as_deref(), from.email.as_str()), (name, email));
        }
        assert!(a.is_me("x@me.anonaddy.me") && !a.is_me("x@anonaddy.me") && !a.is_me("me@x.com.evil"));
    }
}
