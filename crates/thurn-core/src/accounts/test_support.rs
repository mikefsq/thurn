use super::*;
pub(super) fn two_accounts(path: &Path) -> Result<()> {
    let account = |name: &str| format!("[[dav]]\nname='{name}'\nkind='caldav'\nurl='https://{name}.example.org'\nuser='me'\n");
    write_private(path, (account("a") + &account("b")).as_bytes())?;
    Ok(())
}
pub(super) fn tmp(tag: &str) -> Paths {
    let dir = std::env::temp_dir().join(format!("thurn-acct-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") }
}
pub(super) fn legacy_account(spec: &Spec) -> String {
    let text = spec.to_toml().unwrap();
    let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
    let table = doc["account"][0].as_table_mut().unwrap();
    table.remove("id");
    table.remove("display_name");
    table["name"] = toml_edit::value(&spec.name);
    if let Some(password) = &spec.password {
        table["auth"]["password"] = toml_edit::value(password);
    }
    doc.to_string()
}

pub(super) const TEST_TOKEN: &str = r#"{"access_token":"replacement","refresh_token":"test","expires_at":0}"#;
