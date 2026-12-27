//! Compose a reviewed setup from shared settings and the receiver's local preferences.
//! Only the resulting configuration is installed, never the source device's paths.
use super::*;
use anyhow::ensure;
use toml::{Table, Value};

fn keep(target: &mut Table, local: Option<&Table>, fields: &[&str]) {
    for &field in fields {
        match local.and_then(|t| t.get(field)) {
            Some(value) => {
                target.insert(field.to_owned(), value.clone());
            }
            None => {
                target.remove(field);
            }
        }
    }
}

fn section<'a>(table: &'a Table, key: &str) -> Option<&'a Table> {
    table.get(key)?.as_table()
}

fn keep_section(target: &mut Table, local: &Table, key: &str, fields: &[&str]) -> Result<()> {
    let previous = section(local, key);
    if target.contains_key(key) || previous.is_some() {
        let table = target
            .entry(key)
            .or_insert_with(|| Value::Table(Table::new()))
            .as_table_mut()
            .context("Invalid settings section")?;
        keep(table, previous, fields);
    }
    Ok(())
}

fn table_at<'a>(doc: &'a Table, kind: &str, pos: usize) -> Option<&'a Table> {
    doc.get(kind)?.as_array()?.get(pos)?.as_table()
}

fn rows<'a>(doc: &'a mut Table, kind: &str) -> impl Iterator<Item = &'a mut Table> {
    doc.get_mut(kind)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_table_mut)
}

fn same_mailbox(a: &Account, b: &Account) -> bool {
    if a.user().to_lowercase() != b.user().to_lowercase() || a.user().is_empty() {
        return false;
    }
    if let (Some(x), Some(y)) = (&a.imap, &b.imap) {
        x.host.eq_ignore_ascii_case(&y.host) && x.port() == y.port() && x.security == y.security
    } else if let (Some(x), Some(y)) = (&a.jmap, &b.jmap) {
        x.url.trim_end_matches('/') == y.url.trim_end_matches('/')
    } else {
        a.receives_graph() && b.receives_graph()
    }
}

// Prefer a matching storage key. Independently added accounts have distinct keys,
// so a unique server + login match also keeps the receiving device's identity.
fn match_account<'a>(
    key: &str,
    candidates: impl Iterator<Item = (&'a str, bool)>,
) -> Result<Option<(usize, &'a str)>> {
    let mut matches = Vec::new();
    for (i, (name, same)) in candidates.enumerate() {
        if cfg!(any(windows, target_os = "macos"))
            && name != key
            && name.to_lowercase() == key.to_lowercase()
        {
            anyhow::bail!(
                "An account ID in the backup differs only in case from a local ID. Resolve the conflict before importing."
            );
        }
        if name == key {
            ensure!(
                same,
                "The backup and this device use the same account ID for different servers or logins. Resolve the conflict before importing."
            );
            return Ok(Some((i, name)));
        }
        if same {
            matches.push((i, name));
        }
    }
    ensure!(
        matches.len() <= 1,
        "More than one local account matches a server and login in the backup."
    );
    Ok(matches.pop())
}

fn bind(row: &mut Table, source: &str, local: &str, ids: &mut BTreeMap<String, String>) {
    if source != local {
        ids.insert(source.to_owned(), local.to_owned());
        let key = if row.contains_key("id") { "id" } else { "name" };
        row.insert(key.into(), Value::String(local.to_owned()));
    }
}

fn remap(value: Option<&mut Value>, ids: &BTreeMap<String, String>) {
    if let Some(Value::String(name)) = value
        && let Some(local) = ids.get(name)
    {
        name.clone_from(local);
    }
}

fn references(table: &mut Table, ids: &BTreeMap<String, String>) {
    remap(table.get_mut("oauth_account"), ids);
    if let Some(names) = table.get_mut("mail_accounts").and_then(Value::as_array_mut) {
        for name in names {
            remap(Some(name), ids);
        }
    }
}

pub(super) struct Reviewed {
    file: std::path::PathBuf,
    fingerprint: Option<String>,
}

impl Reviewed {
    pub(super) fn verify(&self, paths: &Paths, old: Option<&[u8]>) -> Result<()> {
        ensure!(
            paths.config_file == self.file && old.map(crate::store::sha_hex) == self.fingerprint,
            "Local settings changed after preview. Review the backup again."
        );
        Ok(())
    }
}

pub(super) fn combine(paths: &Paths, text: &str) -> Result<(String, Reviewed)> {
    let current = match std::fs::read_to_string(&paths.config_file) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let fingerprint = current
        .as_ref()
        .map(|s| crate::store::sha_hex(s.as_bytes()));
    let local_text = current.as_deref().unwrap_or("");
    let cfg = validate_text(local_text).context("Cannot read this device’s settings")?;
    let local: Table = toml::from_str(local_text)?;
    let mut out: Table = toml::from_str(text)?;
    // Source archive paths may even use another operating system's syntax.
    keep(
        &mut out,
        Some(&local),
        &[
            "local",
            "view",
            "filters",
            "security",
            "logging",
            "keyserver",
        ],
    );
    keep_section(
        &mut out,
        &local,
        "calendar",
        &[
            "reminders",
            "private_reminders",
            "notify_minutes",
            "sync_minutes",
            "auto_apply",
            "default_calendar",
            "default_task_list",
        ],
    )?;
    keep_section(&mut out, &local, "compose", &["spell", "undo_send_seconds"])?;
    let incoming: Config = toml::from_str(&toml::to_string(&out)?)?;
    let mut ids = BTreeMap::new();
    for (row, a) in rows(&mut out, "account").zip(&incoming.accounts) {
        let matched = match_account(
            &a.name,
            cfg.accounts
                .iter()
                .map(|b| (b.name.as_str(), same_mailbox(a, b))),
        )?;
        let previous = if let Some((index, name)) = matched {
            bind(row, &a.name, name, &mut ids);
            table_at(&local, "account", index)
        } else {
            None
        };
        keep(
            row,
            previous,
            &["sync", "mail_dir", "maildir_name", "mail_archived"],
        );
        if let Some(old) = previous {
            keep(
                row,
                Some(old),
                &["enabled", "mail_enabled", "tasks_enabled"],
            );
            for service in ["dav", "cal"] {
                if !row.contains_key(service) {
                    // A locally configured service can be absent on the source device.
                    keep(row, Some(old), &[service]);
                } else if let Some(dest) = row.get_mut(service).and_then(Value::as_table_mut) {
                    if let Some(saved) = section(old, service) {
                        keep(dest, Some(saved), &["enabled"]);
                    } else {
                        // Adding the definition must not activate a new service.
                        dest.insert("enabled".into(), Value::Boolean(false));
                    }
                }
            }
        }
    }
    for (row, d) in rows(&mut out, "dav").zip(&incoming.dav) {
        let matches = cfg.dav.iter().map(|other| {
            (
                other.name.as_str(),
                d.kind == other.kind
                    && d.url.trim_end_matches('/') == other.url.trim_end_matches('/')
                    && d.user.to_lowercase() == other.user.to_lowercase(),
            )
        });
        if let Some((index, name)) = match_account(&d.name, matches)? {
            bind(row, &d.name, name, &mut ids);
            keep(row, table_at(&local, "dav", index), &["enabled"]);
        }
    }
    for row in rows(&mut out, "account") {
        for identity in rows(row, "identity") {
            if let Some(Value::String(calendar)) = identity.get_mut("calendar")
                && let Some((account, name)) = calendar.split_once('/')
                && let Some(local) = ids.get(account)
            {
                *calendar = format!("{local}/{name}");
            }
        }
        for key in ["cal", "dav"] {
            if let Some(service) = row.get_mut(key).and_then(Value::as_table_mut) {
                references(service, &ids);
            }
        }
    }
    for row in rows(&mut out, "dav") {
        references(row, &ids);
    }
    for row in rows(&mut out, "rule") {
        remap(row.get_mut("account"), &ids);
    }
    // The caller validates the complete result, including collisions from remapping.
    Ok((
        toml::to_string(&out)?,
        Reviewed {
            file: paths.config_file.clone(),
            fingerprint,
        },
    ))
}
