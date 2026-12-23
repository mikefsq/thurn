//! Sign-in, with the tests that remove accounts and open connections.
pub use thurn_auth::oauth::*;

#[cfg(test)]
mod tests {
    use super::{*, testing::revoke_at};
    use crate::{Paths, accounts, config::Config};
    use anyhow::Result;
    use std::fs;

    const GOOGLE: &str = r#"[[account]]
    name="test"
    imap={host="imap.gmail.com",user="me"}
    smtp={host="smtp.gmail.com"}
    identity=[{address="me@example.org"}]
    auth={method="oauth2",provider="google",client_id="desktop"}
    cal={enabled=true}
    dav={enabled=true}
    "#;
    const LINK: &str = r#"[[dav]]
    name="other"
    kind="caldav"
    url="https://apidata.googleusercontent.com/"
    user="me"
    oauth_account="test"
    "#;

    fn profile(text: &str) -> Result<(tempfile::TempDir, Paths, Config)> {
        let root = tempfile::tempdir()?;
        let paths = Paths { config_file: root.path().join("config.toml"), data_dir: root.path().join("data") };
        fs::create_dir_all(&paths.data_dir)?;
        fs::write(&paths.config_file, text)?;
        let cfg = Config::load(&paths.config_file)?;
        Ok((root, paths, cfg))
    }

    fn token() -> Token {
        serde_json::from_str(r#"{"refresh_token":"r +&","access_token":"access","expires_at":0}"#).unwrap()
    }

    #[test]
    fn removal_revokes_google_grant_once() -> Result<()> {
        for (status, body, failed) in [("200 OK", "{}", false), ("400 Bad Request", r#"{"error":"invalid_token"}"#, false),
            ("503 Unavailable", "do not echo this", true)] {
            let (_dir, paths, cfg) = profile(GOOGLE)?;
            let acct = &cfg.accounts[0];
            token().store(acct, &paths)?;
            let server = revoke_at(status, body);
            let (_, _, warning) = accounts::remove_account(&paths, "test", false)?;
            assert_eq!(server.join().unwrap(), ("application/x-www-form-urlencoded".into(), "token=r+%2B%26".into()));
            assert_eq!(warning.is_some(), failed);
            if let Some(msg) = warning { assert!(msg.contains("myaccount.google.com") && !msg.contains("r +&")); }
            assert!(!signed_in(acct, &paths));
            assert!(!crate::store::verify::recovery_needed(&paths)?);
        }
        Ok(())
    }

    #[test]
    fn shared_sign_in_is_not_revoked() -> Result<()> {
        let (_dir, paths, cfg) = profile(&format!("{GOOGLE}{LINK}"))?;
        let acct = &cfg.accounts[0];
        token().store(acct, &paths)?;
        thurn_auth::oauth::revoke::URL.with_borrow_mut(|u| *u = Some("invalid".into()));
        assert!(accounts::remove_account(&paths, "test", false).err().unwrap().to_string().contains("uses this sign-in"));
        assert!(accounts::remove_account(&paths, "other", false)?.2.is_none());
        assert!(signed_in(acct, &paths));
        Ok(())
    }

    #[test]
    fn microsoft_removal_sends_no_revocation() -> Result<()> {
        let (_dir, paths, cfg) = profile(&GOOGLE.replace("google", "microsoft").replace("imap.gmail.com","outlook.office365.com")
            .replace("smtp.gmail.com","smtp.office365.com"))?;
        let acct = &cfg.accounts[0];
        token().store(acct, &paths)?;
        thurn_auth::oauth::revoke::URL.with_borrow_mut(|u| *u = Some("invalid".into()));
        assert!(accounts::remove_account(&paths, "test", false)?.2.is_none());
        assert!(!signed_in(acct, &paths));
        Ok(())
    }

    #[tokio::test]
    async fn foreign_host_refused_before_token_read() -> Result<()> {
        let (_dir, paths, _) = profile(GOOGLE)?;
        let foreign = "foreign.example.org";
        for host in ["imap.gmail.com", "smtp.gmail.com"] {
            let cfg: Config = toml::from_str(&GOOGLE.replace(host, foreign))?;
            assert!(Config::validate(&cfg).unwrap_err().to_string().contains(foreign));
            let acct = &cfg.accounts[0];
            let err = if host.starts_with("imap") { crate::imap::connect(acct, &paths).await.err() }
                else { crate::send::test_smtp(acct, &paths).await.err() };
            assert!(err.unwrap().to_string().contains(foreign));
        }
        for dav in ["url='https://foreign.example.org/'",
            "url='https://www.googleapis.com/', allowed_origins=['https://foreign.example.org']"] {
            let cfg: Config = toml::from_str(&GOOGLE.replace("cal={enabled=true}", &format!("cal={{{dav}}}")))?;
            assert!(Config::validate(&cfg).is_err());
            let acct = &cfg.accounts[0];
            let err = crate::dav_client::client_for(acct, &paths, acct.cal.as_ref().unwrap(), thurn_net::dav::Kind::Calendars).await.err().unwrap();
            assert!(err.to_string().contains("Google"), "{err:#}");
        }
        let linked = format!("{GOOGLE}{LINK}").replace("apidata.googleusercontent.com", foreign);
        assert!(Config::validate(&toml::from_str(&linked)?).unwrap_err().to_string().contains(foreign));
        assert!(!crate::secrets::credentials_read());
        assert!(!paths.data_dir.join("credentials.lock").exists());
        Ok(())
    }
}
