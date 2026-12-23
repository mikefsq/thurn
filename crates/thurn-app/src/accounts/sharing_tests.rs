use crate::{sharing::{*, testing::*}};
use anyhow::Result;
use std::fs;
use tokio::net::TcpListener;

#[tokio::test]
async fn doctor_only_lists_storage_and_skips_unconfigured_smtp() -> Result<()> {
    let (_dir, paths, cfg, mut s, _) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    let bucket = std::sync::Arc::new(std::sync::Mutex::new(Bucket::default()));
    let server = tokio::spawn(mock(listener, bucket.clone()));
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let plan = crate::accounts::full_doctor_plan(&cfg, &paths);
    assert_eq!(plan.len(), 3);
    assert!(plan[1].skipped());
    let step = &plan[2];
    assert_eq!(step.storage().unwrap().id, s.id);
    let result = step.run(&paths).await.result.unwrap();
    assert!(result.contains("listing succeeded") && result.contains("not tested"));
    assert_eq!(bucket.lock().unwrap().uploads, 0);
    server.abort();
    Ok(())
}

#[test]
fn account_and_rule_save_together() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    let config = r#"[[account]]
name="a"
[[account.identity]]
address="a@example.org"
[account.imap]
host="unused.invalid"
user="a"
[account.auth]
method="password"
"#;
    fs::write(&paths.config_file, config)?;
    Accounts::save(&paths, s.clone(), "fixture")?;
    let change = RuleChange {
        previous: Rule::off(),
        rule: automatic(&s),
        target: s.target(),
    };
    let update = |port| {
        crate::accounts::update_settings(
            &paths,
            "a",
            &[(vec!["imap", "port"], crate::accounts::Value::Int(port))],
            Some(&change),
            &[],
        )
    };
    assert!(update(100000).is_err());
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
    crate::secrets::set("password", "a", "old")?;
    crate::secrets::fail_next_write();
    let failed = crate::accounts::update_settings(
        &paths,
        "a",
        &[],
        Some(&change),
        &[("password", "new".to_owned())],
    );
    assert!(failed.is_err());
    assert_eq!(
        crate::secrets::lookup("password", "a")?.as_deref(),
        Some("old")
    );
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
    assert_eq!(fs::read_to_string(&paths.config_file)?, config);
    update(993)?;
    assert_eq!(Accounts::load(&paths)?.rule("a"), change.rule);
    assert!(update(123).is_err());
    s.prefix = "new".into();
    Accounts::save(&paths, s, "")?;
    assert!(update(123).is_err());
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
    Ok(())
}
