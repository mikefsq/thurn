use super::*;
use crate::{accounts, config::Config};
use std::{fs, io::Write};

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

fn revoke_at(status: &'static str, response: &'static str) -> std::thread::JoinHandle<(String, String)> {
    let (url, server) = http_tests::endpoint(status, response);
    revoke::URL.with_borrow_mut(|u| *u = Some(url));
    server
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
    revoke::URL.with_borrow_mut(|u| *u = Some("invalid".into()));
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
    revoke::URL.with_borrow_mut(|u| *u = Some("invalid".into()));
    assert!(accounts::remove_account(&paths, "test", false)?.2.is_none());
    assert!(!signed_in(acct, &paths));
    Ok(())
}

#[test]
fn second_fastmail_sign_in_revokes_replaced_token() -> Result<()> {
    let (_dir, paths, cfg) = profile(&GOOGLE.replace("google", "fastmail").replace("gmail.com","fastmail.com"))?;
    let acct = &cfg.accounts[0];
    let mut tok = token();
    tok.client_id = Some("desktop".into());
    tok.store(acct, &paths)?;
    let server = revoke_at("200 OK", "{}");
    tok.store(acct, &paths)?;
    assert!(!server.is_finished());
    tok.refresh_token = "replacement".into();
    tok.store(acct, &paths)?;
    assert_eq!(server.join().unwrap().1, "token=r+%2B%26&client_id=desktop");
    assert_eq!(store_key::read(&paths, &Key::primary("test"))?.unwrap().token.refresh_token, "replacement");
    Ok(())
}

#[test]
fn sign_out_revokes_and_keeps_settings() -> Result<()> {
    let (_dir, paths, cfg) = profile(GOOGLE)?;
    let acct = &cfg.accounts[0];
    token().store(acct, &paths)?;
    crate::secrets::set("client_secret","test","preserve")?;
    fs::create_dir_all(paths.mail())?;
    fs::write(paths.mail().join("keep"), "message")?;
    assert!(requires_sign_out(acct, &paths));
    let mut concurrent = token();
    concurrent.refresh_token = "other".into();
    assert!(concurrent.store(acct, &paths).is_err());
    let server = revoke_at("200 OK", "{}");
    assert!(accounts::credentials::sign_out(&paths, "test")?.is_none());
    assert_eq!(server.join().unwrap().1, "token=r+%2B%26");
    assert_eq!(fs::read_to_string(&paths.config_file)?, GOOGLE);
    assert_eq!(fs::read_to_string(paths.mail().join("keep"))?, "message");
    assert_eq!(crate::secrets::get("client_secret","test").as_deref(), Some("preserve"));
    assert!(!signed_in(acct, &paths));
    assert!(store_key::lock(&paths)?.load("test", &Key::primary("test")).is_err());
    assert!(!requires_sign_out(acct, &paths));
    concurrent.store(acct, &paths)?;
    assert!(signed_in(acct, &paths));
    Ok(())
}

fn exchange_google(config: &Config, response: &'static str) -> Result<Token> {
    let acct = &config.accounts[0];
    let s = begin(acct, false, config)?;
    let addr = s.listener.as_ref().unwrap().local_addr()?;
    let mut browser = std::net::TcpStream::connect(addr)?;
    write!(browser, "GET /?code=sample&state={} HTTP/1.1\r\nHost: {addr}\r\n\r\n", s.state)?;
    let mut cfg = oauth_cfg(acct)?;
    let (url, server) = http_tests::endpoint("200 OK", response);
    cfg.ep.token = url;
    let result = exchange_with_config(acct, cfg, s, None);
    server.join().unwrap();
    result
}

#[test]
fn google_requests_only_the_selected_services() -> Result<()> {
    let base = "[[account]]\nname='test'\nimap={host='imap.gmail.com',user='me'}\nidentity=[{address='me@example.org'}]\n";
    let auth = "method='oauth2',provider='google',client_id='desktop'";
    let (mail, cal, card, tasks) = ("https://mail.google.com/", "https://www.googleapis.com/auth/calendar",
        "https://www.googleapis.com/auth/carddav", GOOGLE_TASKS);
    for (settings, scopes) in [
        (format!("auth={{{auth}}}\n"), vec![mail]),
        (format!("auth={{{auth},mail_password=true}}\ncal={{enabled=true}}\n"), vec![cal]),
        (format!("auth={{{auth},mail_password=true}}\ntasks_enabled=true\ndav={{enabled=true}}\ncal={{enabled=false}}\n"), vec![card, tasks]),
        (format!("auth={{{auth}}}\ntasks_enabled=true\ndav={{enabled=true}}\ncal={{enabled=true}}\n"), vec![mail, card, cal, tasks]),
    ] {
        let (_dir, paths, cfg) = profile(&format!("{base}{settings}"))?;
        let s = begin(&cfg.accounts[0], false, &cfg)?;
        assert_eq!(s.requested, scopes.join(" "));
        assert!(!needs_consent(&cfg.accounts[0], &paths, &cfg));
        let mut tok = token();
        tok.scope = Some(format!("openid {}", scopes.join(" ")));
        tok.store(&cfg.accounts[0], &paths)?;
        assert!(!needs_consent(&cfg.accounts[0], &paths, &cfg));
        let mut more = cfg.clone();
        let on = Some(crate::config::Dav { enabled: Some(true), ..Default::default() });
        more.accounts[0].cal = on.clone();
        more.accounts[0].dav = on;
        assert_eq!(needs_consent(&more.accounts[0], &paths, &more), scopes.len() < 4);
        crate::secrets::delete(store_key::KIND, &Key::primary("test").name())?;
    }
    let (_dir, _, cfg) = profile(&format!("{base}auth={{{auth},mail_password=true}}\n"))?;
    assert!(begin(&cfg.accounts[0], false, &cfg).err().unwrap().to_string().contains("Enable a service"));
    Ok(())
}

#[test]
fn missing_mail_scope_is_not_stored() -> Result<()> {
    let (_dir, paths, cfg) = profile(GOOGLE)?;
    let denied = exchange_google(&cfg, r#"{"scope":"https://www.googleapis.com/auth/calendar","refresh_token":"r","access_token":"a"}"#);
    assert!(denied.err().unwrap().to_string().contains("Gmail"));
    assert!(!signed_in(&cfg.accounts[0], &paths));
    Ok(())
}

#[test]
fn missing_calendar_scope_disables_calendar() -> Result<()> {
    let (_dir, paths, cfg) = profile(&format!("{GOOGLE}{LINK}"))?;
    let tok = exchange_google(&cfg, r#"{"scope":"openid https://mail.google.com/ https://www.googleapis.com/auth/carddav","refresh_token":"r","access_token":"a"}"#)?;
    let msg = tok.store(&cfg.accounts[0], &paths)?.unwrap();
    assert!(msg.contains("Calendar"));
    let cfg = Config::load(&paths.config_file)?;
    let acct = &cfg.accounts[0];
    assert!(signed_in(acct, &paths) && !calendars_on(acct) && contacts_on(acct));
    assert_eq!(cfg.dav[0].enabled, Some(false));
    Ok(())
}

#[test]
fn missing_contacts_preserves_calendar_and_unrelated_accounts() -> Result<()> {
    let other = GOOGLE.replace("name=\"test\"", "name=\"other\"");
    let (_dir, paths, cfg) = profile(&format!("{GOOGLE}{other}"))?;
    let tok = exchange_google(&cfg, r#"{"scope":"https://mail.google.com/ https://www.googleapis.com/auth/calendar","refresh_token":"r","access_token":"a"}"#)?;
    let msg = tok.store(&cfg.accounts[0], &paths)?.unwrap();
    assert!(msg.contains("Contacts"));
    let cfg = Config::load(&paths.config_file)?;
    assert!(!contacts_on(&cfg.accounts[0]) && calendars_on(&cfg.accounts[0]));
    assert!(contacts_on(&cfg.accounts[1]) && calendars_on(&cfg.accounts[1]));
    Ok(())
}

#[test]
fn refresh_without_scope_keeps_granted_set() -> Result<()> {
    let mut tok = token();
    assert!(tok.scope.is_none());
    tok.check_scopes(Provider::Google, "https://mail.google.com/")?;
    tok.scope = Some("Mail.ReadWrite".into());
    tok.check_scopes(Provider::Microsoft, &format!("{GRAPH_MAIL_RW} {GRAPH_CONTACTS}"))?;
    assert!(tok.denied.contacts);
    assert!(tok.check_scopes(Provider::Microsoft, GRAPH_MAIL_SEND).is_err());
    let mut refreshed = token().refreshed(tok);
    assert_eq!(refreshed.scope.as_deref(), Some("Mail.ReadWrite"));
    assert!(refreshed.check_scopes(Provider::Fastmail, "urn:ietf:params:oauth:scope:mail").is_err());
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
        let err = crate::dav_client::client_for(acct, &paths, acct.cal.as_ref().unwrap(), thurn_dav::Kind::Calendars).await.err().unwrap();
        assert!(err.to_string().contains("Google"), "{err:#}");
    }
    let linked = format!("{GOOGLE}{LINK}").replace("apidata.googleusercontent.com", foreign);
    assert!(Config::validate(&toml::from_str(&linked)?).unwrap_err().to_string().contains(foreign));
    assert!(!crate::secrets::credentials_read());
    assert!(!paths.data_dir.join("credentials.lock").exists());
    Ok(())
}

#[test]
fn rejected_graph_cache_renews_once_under_contention() -> Result<()> {
    graph_renewal(false)
}

#[test]
fn revoked_grant_keeps_the_sign_in_message() -> Result<()> {
    graph_renewal(true)
}

fn graph_renewal(revoked: bool) -> Result<()> {
    // The vault and test token endpoint are process globals.
    const CHILD: &str = "THURN_TEST_GRAPH_RENEW";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let (_dir, paths, cfg) = profile(
        &GOOGLE
            .replace("google", "microsoft")
            .replace("imap.gmail.com", "outlook.office365.com")
            .replace("smtp.gmail.com", "smtp.office365.com"),
    )?;
    let acct = &cfg.accounts[0];
    crate::secrets::open_vault(&paths, "fixture password".to_owned().into(), true)?;
    let main = Key::primary(&acct.name);
    store_key::lock(&paths)?.save(&main, token())?;
    store_key::lock(&paths)?.save(&main.graph("m")?, Token { expires_at: i64::MAX, ..token() })?;
    if revoked {
        let (url, server) = http_tests::endpoint("400 Bad Request", r#"{"error":"invalid_grant","error_description":"AADSTS70000"}"#);
        ROTATION_TEST.set(reqwest::Url::parse(&url)?.port().unwrap()).unwrap();
        let err = crate::send::block_on(graph_mail_token_except(acct, &paths, "access")).unwrap_err();
        assert!(format!("{err:#}").contains("AADSTS70000") && err.to_string().contains("sign in again"), "{err:#}");
        assert!(crate::sync::retry::needs_sign_in(&err));
        assert!(!err.to_string().contains("Approval required"));
        assert!(server.join().unwrap().1.contains("refresh_token="));
        return Ok(());
    }
    let (url, server) =
        http_tests::endpoint("200 OK", r#"{"access_token":"fresh","refresh_token":"rotated","expires_in":3600}"#);
    ROTATION_TEST.set(reqwest::Url::parse(&url)?.port().unwrap()).unwrap();
    crate::send::block_on(async {
        assert_eq!(graph_mail_token(acct, &paths).await?, "access");
        let (a, b) = tokio::join!(
            graph_mail_token_except(acct, &paths, "access"),
            graph_mail_token_except(acct, &paths, "access")
        );
        assert_eq!(a?, "fresh");
        assert_eq!(b?, "fresh");
        crate::graph::client::tests::second_unauthorized(acct, &paths).await
    })?;
    assert!(server.join().unwrap().1.contains("refresh_token=r+%2B%26"));
    assert_eq!(store_key::read(&paths, &main)?.unwrap().token.refresh_token, "rotated");
    Ok(())
}

#[test]
fn tokens_never_reach_plain_files() -> Result<()> {
    let (root, paths, cfg) = profile(GOOGLE)?;
    let acct = &cfg.accounts[0];
    let t = exchange_google(&cfg, r#"{"access_token":"unique-access-token-4019","refresh_token":"unique-refresh-token-4019"}"#)?;
    t.store(acct, &paths)?;
    assert!(signed_in(acct, &paths));
    let mut dirs = vec![root.path().to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let data = fs::read(&path)?;
            for marker in [&t.access_token, &t.refresh_token] {
                assert!(!data.windows(marker.len()).any(|b| b == marker.as_bytes()), "{path:?}");
            }
        }
    }
    Ok(())
}
