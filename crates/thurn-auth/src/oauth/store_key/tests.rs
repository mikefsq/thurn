use super::*;
use crate::oauth::{self, encode_token};
use std::path::PathBuf;

fn profile(root: &Path, names: &[&str]) -> Result<Paths> {
    let paths = Paths { config_file: root.join("config.toml"), data_dir: root.join("data") };
    fs::create_dir_all(paths.tokens())?;
    let text: String = names
        .iter()
        .map(|name| {
            format!(
                r#"[[account]]
name='{name}'
identity=[{{address="fixture@example.org"}}]
imap={{host="imap.gmail.com", user="me"}}
auth={{method="oauth2",provider="google",client_id="fixture"}}
"#
            )
        })
        .collect();
    fs::write(&paths.config_file, text)?;
    Ok(paths)
}

fn token(access: &str) -> Token {
    Token { provider: None, scope: None, denied: Default::default(), client_id: None, access_token: access.into(), refresh_token: "r0".into(), expires_at: 0 }
}

fn legacy(paths: &Paths, name: &str, value: &str) -> Result<PathBuf> {
    let path = paths.tokens().join(format!("{name}.json"));
    let raw = serde_json::to_vec(&token(value))?;
    filesystem::replace_private(&path, encode_token(&raw)?.as_ref())?;
    Ok(path)
}

#[test]
fn names_are_confined_and_bound_to_purpose() -> Result<()> {
    let mut seen = BTreeSet::new();
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["older/account"])?;
    #[cfg(unix)]
    assert!(Config::validate(&Config::load(&p.config_file)?).is_err());
    #[cfg(windows)]
    assert!(Config::load(&p.config_file).is_err());
    for name in ["account", "older/account", "../../x", "home.graph-s", "home", "0ab875aa-3762-4a17-bee7-a1391c555ee4"]
    {
        let key = Key::primary(name);
        for k in [&key, &key.graph("s")?] {
            assert_eq!(p.credentials().join(k.name()).parent(), Some(p.credentials().as_path()));
            assert!(Key::parse(&k.name()).as_ref() == Some(k));
            assert!(seen.insert(k.name()));
        }
    }
    let key = Key::primary("home");
    let data = serde_json::to_vec(&Entry::fresh(&key, token("demo")))?;
    assert!(Entry::decode(&key.graph("s")?, &data).is_err());
    assert!(Entry::decode(&Key::primary("other"), &data).is_err());
    let planted = format!("../credentials-v2/{}", key.name());
    assert!(!safe(&planted));
    assert!(!safe("..") && !safe(".") && !safe("a\\b"));
    Ok(())
}

#[test]
fn inventory_is_read_only_and_ambiguous_sign_ins_stay_separate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut names = vec!["home", "home.graph-s", "account"];
    if cfg!(unix) {
        names.extend(["older/account", "../outside"]);
    }
    let p = profile(root.path(), &names)?;
    let cfg = Config::load(&p.config_file)?;
    let original = legacy(&p, "home", "primary")?;
    let outside = p.data_dir.join("outside.json");
    fs::write(&outside, encode_token(&serde_json::to_vec(&token("outside"))?)?)?;
    let shared = legacy(&p, "home.graph-s", "unsure")?;
    let bytes = fs::read(&original)?;
    secrets::set("oauth", "account.json", "ambiguous")?;
    let inv = Inventory::new(["home", "home.graph-s", "older/account", "account", "../outside"]);
    assert!(inv.files["account"].is_some() && inv.ring["account"].is_none());
    assert!(inv.files["home.graph-s"].is_none());
    let cleanup = crate::oauth::credentials::plan(&p, &cfg, [], true);
    assert!(cleanup.is_empty());
    assert!(cleanup.shared.iter().any(|name| name == "home.graph-s.json"));
    assert!(!oauth::signed_in(&cfg.accounts[0], &p));
    assert_eq!(fs::read(&original)?, bytes);
    assert!(!p.data_dir.join("shared-sign-ins.json").exists());
    assert!(migrate(&p)?.iter().any(|s| s.starts_with("home.graph-s: Sign in again")));
    assert!(shared.exists() && outside.exists() && !original.exists());
    assert_eq!(read(&p, &Key::primary("home"))?.unwrap().token.bearer(), "primary");
    assert!(read(&p, &Key::primary("home").graph("s")?)?.is_none());
    assert!(!oauth::signed_in(&cfg.accounts[1], &p));
    token("separate").store(&cfg.accounts[1], &p)?;
    let mut renamed = cfg.accounts[1].clone();
    renamed.display_name = Some("Other".into());
    assert!(oauth::signed_in(&renamed, &p));
    assert!(!migrate(&p)?.iter().any(|warning| warning.contains("home.graph-s")));
    assert_eq!(secrets::lookup("oauth", "account.json")?.as_deref(), Some("ambiguous"));
    profile(root.path(), &["home"])?;
    migrate(&p)?;
    assert!(shared.exists());
    assert!(read(&p, &Key::primary("home").graph("s")?)?.is_none());
    Ok(())
}

#[test]
fn report_conflicting_legacy_copy_once_per_change() -> Result<()> {
    let root = tempfile::tempdir()?;
    let owner = "0ab875aa-3762-4a17-bee7-a1391c555ee4";
    let p = profile(root.path(), &[owner])?;
    let config = fs::read_to_string(&p.config_file)?;
    fs::write(&p.config_file, config.replace("[[account]]", "[[account]]\ndisplay_name='Work'"))?;
    let key = Key::primary(owner);
    lock(&p)?.save(&key, token("current"))?;
    let old = legacy(&p, owner, "old")?;
    let notices = migrate(&p)?;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("Work") && !notices[0].contains(owner));
    lock(&p)?.save(&key, token("refreshed"))?;
    assert!(migrate(&p)?.is_empty());
    legacy(&p, owner, "changed")?;
    assert_eq!(migrate(&p)?.len(), 1);
    assert!(migrate(&p)?.is_empty());
    assert!(old.exists());
    assert_eq!(read(&p, &key)?.unwrap().token.bearer(), "refreshed");
    fs::remove_file(old)?;
    assert!(migrate(&p)?.is_empty());
    legacy(&p, owner, "changed")?;
    assert_eq!(migrate(&p)?.len(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn leftover_keyring_copy_does_not_replace_or_repeat() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["kept"])?;
    legacy(&p, "kept", "from-file")?;
    let old = serde_json::to_string(&token("from-keyring"))?;
    secrets::set("oauth", "kept.json", &old)?;
    assert_eq!(migrate(&p)?.len(), 1);
    assert!(migrate(&p)?.is_empty());
    assert_eq!(read(&p, &Key::primary("kept"))?.unwrap().token.bearer(), "from-file");
    assert_eq!(secrets::lookup("oauth", "kept.json")?, Some(old));
    Ok(())
}

#[test]
fn recover_interrupted_migration_and_rotations() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["demo"])?;
    let key = Key::primary("demo");
    for (new_source, refreshed) in [(false, false), (true, false), (true, true)] {
        let path = legacy(&p, "demo", "original")?;
        let held = lock(&p)?;
        let src = held.source("demo.json", true)?.unwrap();
        held.publish(Entry { v: 2, key: key.clone(), token: src.token, origin: Some(src.origin) })?;
        if new_source {
            legacy(&p, "demo", "rotated")?;
        }
        if refreshed {
            held.save(&key, token("refreshed"))?;
        }
        drop(held);
        let warnings = migrate(&p)?;
        assert_eq!(!warnings.is_empty(), refreshed);
        assert_eq!(path.exists(), refreshed);
        assert_eq!(
            read(&p, &key)?.unwrap().token.bearer(),
            if refreshed {
                "refreshed"
            } else if new_source {
                "rotated"
            } else {
                "original"
            }
        );
    }
    let cache = legacy(&p, "demo.graph-c", "calendar")?;
    migrate(&p)?;
    assert!(!cache.exists());
    assert_eq!(read(&p, &key.graph("c")?)?.unwrap().token.bearer(), "calendar");
    assert_eq!(read(&p, &key)?.unwrap().token.bearer(), "refreshed");
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_write_and_symlinks_keep_source_safe() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["demo"])?;
    let path = legacy(&p, "demo", "original")?;
    let other = root.path().join("outside");
    fs::rename(&path, &other)?;
    std::os::unix::fs::symlink(&other, &path)?;
    assert!(!migrate(&p)?.is_empty());
    assert!(read(&p, &Key::primary("demo"))?.is_none());
    legacy(&p, "demo", "new")?;
    assert_eq!(permissions::mode(&fs::metadata(&path)?) & 0o077, 0);
    secrets::fail_next_write();
    assert!(!migrate(&p)?.is_empty() && path.exists());
    assert!(migrate(&p)?.is_empty() && !path.exists());
    assert!(other.exists());
    assert_eq!(read(&p, &Key::primary("demo"))?.unwrap().token.bearer(), "new");
    Ok(())
}

#[cfg(unix)]
#[test]
fn migrate_keyring_then_remove_only_verified_account() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["one", "two"])?;
    secrets::set("oauth", "one.json", &serde_json::to_string(&token("one"))?)?;
    assert!(migrate(&p)?.is_empty());
    assert!(!secrets::contains("oauth", "one.json"));
    let one = Key::primary("one");
    let two = Key::primary("two");
    lock(&p)?.save(&two, token("other"))?;
    let foreign = one.graph("t")?;
    secrets::set(KIND, &foreign.name(), &serde_json::to_string(&Entry::fresh(&two, token("foreign")))?)?;
    assert!(read(&p, &foreign).is_err());
    profile(root.path(), &["two"])?;
    let text = fs::read_to_string(&p.config_file)?;
    let plan = crate::oauth::credentials::plan(&p, &Config::load(&p.config_file)?, ["one"], false);
    plan.remove(&p, &text)?;
    assert!(read(&p, &one)?.is_none());
    assert!(read(&p, &two)?.is_some() && secrets::contains(KIND, &foreign.name()));
    Ok(())
}

// Run each vault in its own process. The parent only serves synthetic tokens.
#[test]
fn two_processes_rotate_one_profile() -> Result<()> {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::{Duration, Instant},
    };
    const CHILD: &str = "THURN_ROTATION_TEST_HOME";
    const COUNT: usize = 50;
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let p = Paths { config_file: root.join("config.toml"), data_dir: root.join("data") };
        let port = std::env::var("THURN_ROTATION_PORT")?.parse()?;
        oauth::ROTATION_TEST.set(port).unwrap();
        secrets::open_vault(&p, "fixture password".to_owned().into(), false)?;
        let cfg = Config::load(&p.config_file)?;
        for _ in 0..COUNT {
            assert!(migrate(&p)?.is_empty());
            tokio::runtime::Runtime::new()?.block_on(oauth::access_token(&cfg.accounts[0], &p))?;
        }
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["rotate"])?;
    let source = legacy(&p, "rotate", "initial")?;
    // Do not install this vault in the parent test harness.
    secrets::test_vault(&p, true)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let spawn = || {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "oauth::store_key::tests::two_processes_rotate_one_profile"])
            .env(CHILD, root.path())
            .env("THURN_ROTATION_PORT", port.to_string())
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .stdout(std::process::Stdio::null())
            .spawn()
    };
    let mut children = [spawn()?, spawn()?];
    let start = Instant::now();
    let mut n = 0;
    let mut responses = Vec::new();
    loop {
        if start.elapsed() > Duration::from_secs(60) {
            for child in &mut children {
                let _ = child.kill();
            }
            anyhow::bail!("credential lock timed out");
        }
        match listener.accept() {
            Ok((mut socket, _)) => {
                // macOS inherits the listener's nonblocking mode on accept.
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut input = BufReader::new(&socket);
                let mut len = 0;
                for line in (&mut input).lines() {
                    let line = line?;
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                        len = v.parse()?;
                    }
                }
                let mut request = vec![0; len];
                input.read_exact(&mut request)?;
                let fields = form_urlencoded::parse(&request).into_owned().collect::<BTreeMap<_, _>>();
                responses.push(fields["refresh_token"].clone());
                n += 1;
                let body = format!(r#"{{"access_token":"a","refresh_token":"r{n}","expires_in":0}}"#);
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if children.iter_mut().all(|child| child.try_wait().unwrap().is_some()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e.into()),
        }
    }
    for child in &mut children {
        assert!(child.wait()?.success());
    }
    assert_eq!(responses, (0..2 * COUNT).map(|i| format!("r{i}")).collect::<Vec<_>>());
    assert!(!source.exists());
    let key = Key::primary("rotate");
    #[cfg(unix)]
    let entry = { Entry::decode(&key, secrets::test_vault(&p, false)?.unwrap().as_bytes())? };
    #[cfg(windows)]
    let entry = read(&p, &key)?.unwrap();
    assert_eq!(entry.token.refresh_token, format!("r{}", 2 * COUNT));
    assert!(entry.origin.is_none());
    Ok(())
}

#[test]
fn signing_in_rejects_removed_accounts_and_clears_old_graph_scopes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = profile(root.path(), &["home"])?;
    let text = fs::read_to_string(&p.config_file)?.replace("google", "microsoft").replace("imap.gmail.com", "outlook.office365.com");
    fs::write(&p.config_file, &text)?;
    let acct = &Config::load(&p.config_file)?.accounts[0];
    let cache = Key::primary("home").graph("s")?;
    lock(&p)?.save(&cache, token("old"))?;
    token("fresh").store(acct, &p)?;
    assert!(read(&p, &cache)?.is_none());
    fs::write(&p.config_file, "")?;
    assert!(token("late").store(acct, &p).is_err());
    assert_eq!(read(&p, &Key::primary("home"))?.unwrap().token.bearer(), "fresh");
    Ok(())
}

#[test]
fn old_name_resembling_v2_cannot_take_over_another_sign_in() -> Result<()> {
    let root = tempfile::tempdir()?;
    let first = Key::primary("first");
    let name = first.name();
    let p = profile(root.path(), &["first", &name])?;
    legacy(&p, &name, "second")?;
    lock(&p)?.save(&first, token("first"))?;
    assert!(migrate(&p)?.is_empty());
    assert_eq!(read(&p, &first)?.unwrap().token.bearer(), "first");
    assert_eq!(read(&p, &Key::primary(&name))?.unwrap().token.bearer(), "second");
    Ok(())
}
