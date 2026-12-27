//! A portable setup for each provider account, independent of local storage
//! keys. Existing connections are never redirected by an incoming record.
use super::*;
use crate::config::{DavKind, edit::validate_text};
use crate::store::sha_hex;
use toml::{Table, Value as Field};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    section: String,
    label: String,
    color: Option<String>,
    setup: Table,
    #[serde(default)]
    signatures: Vec<crate::config::Signature>,
}

fn identities(cfg: &Config) -> Result<BTreeMap<String, String>> {
    let mut ids = BTreeMap::new();
    for a in &cfg.accounts {
        let id = mapping::mail_identity(a)?;
        ids.insert(a.name.clone(), id);
    }
    for d in &cfg.dav {
        let kind = if d.kind == DavKind::Carddav {
            "contacts"
        } else {
            "calendar"
        };
        let id = sha_hex(&serde_json::to_vec(&(
            kind,
            d.user.to_lowercase(),
            d.url.trim_end_matches('/'),
        ))?);
        ids.insert(d.name.clone(), id);
    }
    let unique: BTreeSet<_> = ids.values().collect();
    ensure!(
        unique.len() == ids.len(),
        "Multiple accounts use the same login and server. Resolve duplicate accounts before syncing account settings."
    );
    Ok(ids)
}

fn references(row: &mut Table, ids: &BTreeMap<String, String>) -> Result<()> {
    let convert = |v: &mut Field| -> Result<()> {
        let key = v.as_str().context("Invalid account reference")?;
        *v = Field::String(
            ids.get(key)
                .context("Missing linked account in Sync")?
                .clone(),
        );
        Ok(())
    };
    if let Some(v) = row.get_mut("oauth_account") {
        convert(v)?;
    }
    if let Some(list) = row.get_mut("mail_accounts").and_then(Field::as_array_mut) {
        for v in list {
            convert(v)?;
        }
    }
    Ok(())
}

// Project on both write and read. In particular, never accept command strings,
// paths, credentials, grants, extra trusted origins or a remote storage alias.
fn portable(section: &str, mut row: Table, ids: &BTreeMap<String, String>) -> Result<Table> {
    let service = |key: &str| {
        matches!(
            key,
            "enabled" | "url" | "user" | "oauth_account" | "mail_accounts" | "jmap"
        )
    };
    match section {
        "account" => {
            row.retain(|key, _| {
                matches!(
                    key,
                    "enabled"
                        | "mail_enabled"
                        | "tasks_enabled"
                        | "identity"
                        | "imap"
                        | "jmap"
                        | "smtp"
                        | "graph"
                        | "auth"
                        | "cal"
                        | "dav"
                        | "folders"
                )
            });
            if let Some(auth) = row.get_mut("auth").and_then(Field::as_table_mut) {
                auth.retain(|k, _| matches!(k, "method" | "provider" | "tenant" | "mail_password"));
            }
            for key in ["cal", "dav"] {
                if let Some(d) = row.get_mut(key).and_then(Field::as_table_mut) {
                    d.retain(|k, _| service(k));
                    references(d, ids)?;
                }
            }
            for item in row
                .get_mut("identity")
                .and_then(Field::as_array_mut)
                .into_iter()
                .flatten()
            {
                let i = item.as_table_mut().context("Invalid sender identity")?;
                i.retain(|k, _| {
                    matches!(
                        k,
                        "address"
                            | "name"
                            | "sign"
                            | "encrypt"
                            | "crypto"
                            | "use_signature"
                            | "signature"
                            | "signature_html"
                            | "calendar"
                    )
                });
            }
        }
        "dav" => {
            row.retain(|k, _| k == "kind" || service(k));
            references(&mut row, ids)?;
        }
        _ => anyhow::bail!("Unknown account type in Sync"),
    }
    Ok(row)
}

// Service switches are defaults on a new device. Later edits to them stay local.
// Preserve case-only login differences without sending them back as new edits.
fn device_fields(row: &mut Table, source: &Table) {
    fn copy(row: &mut Table, old: &Table, key: &str) {
        if let Some(v) = old.get(key) {
            row.insert(key.into(), v.clone());
        } else {
            row.remove(key);
        }
    }
    fn spelling(row: &mut Table, old: &Table) {
        if let (Some(a), Some(b)) = (
            row.get("user").and_then(Field::as_str),
            old.get("user").and_then(Field::as_str),
        ) && a.to_lowercase() == b.to_lowercase()
        {
            copy(row, old, "user");
        }
    }
    spelling(row, source);
    for key in ["enabled", "mail_enabled", "tasks_enabled"] {
        copy(row, source, key);
    }
    for key in ["imap", "smtp", "jmap", "dav", "cal"] {
        // A provider service that has never been enabled may have no table.
        // Creating just its switch must not change another device's settings.
        if matches!(key, "cal" | "dav") && row.contains_key(key) != source.contains_key(key) {
            let owner = if row.contains_key(key) { &*row } else { source };
            if owner.get(key).and_then(Field::as_table).is_some_and(|t| {
                t.iter().all(|(k, v)| {
                    k == "enabled"
                        || (k == "jmap" && owner.contains_key("jmap") && v.as_bool() == Some(true))
                })
            }) {
                copy(row, source, key);
            }
        }
        if let (Some(a), Some(b)) = (
            row.get_mut(key).and_then(Field::as_table_mut),
            source.get(key).and_then(Field::as_table),
        ) {
            spelling(a, b);
            if matches!(key, "cal" | "dav") {
                copy(a, b, "enabled");
            }
        }
    }
}

// Distinguish changes to ordinary account preferences from changes to where
// secrets may be sent. Never reuse a local credential slot for a new endpoint.
fn destination(setup: &Table) -> Table {
    let mut out = setup.clone();
    out.retain(|key, _| {
        matches!(
            key,
            "imap" | "smtp" | "jmap" | "cal" | "dav" | "auth" | "url" | "user" | "oauth_account"
        )
    });
    for (_, v) in out.iter_mut() {
        if let Some(t) = v.as_table_mut() {
            for field in ["enabled", "mail_accounts", "save_sent"] {
                t.remove(field);
            }
            if let Some(Field::String(user)) = t.get_mut("user") {
                *user = user.to_lowercase();
            }
        }
    }
    if let Some(Field::String(user)) = out.get_mut("user") {
        *user = user.to_lowercase();
    }
    out
}

fn preserve_local(row: &mut Table, old: &Table, same_destination: bool) {
    device_fields(row, old);
    let keep = |row: &mut Table, old: &Table, keys: &[&str]| {
        for &key in keys {
            if let Some(value) = old.get(key) {
                row.insert(key.into(), value.clone());
            }
        }
    };
    keep(row, old, &["sync", "mail_dir", "mail_archived"]);
    if let (Some(new), Some(existing)) = (
        row.get_mut("identity").and_then(Field::as_array_mut),
        old.get("identity").and_then(Field::as_array),
    ) {
        for item in new.iter_mut().filter_map(Field::as_table_mut) {
            if let Some(matched) = existing
                .iter()
                .filter_map(Field::as_table)
                .find(|i| i.get("address") == item.get("address"))
            {
                keep(item, matched, &["pgp_key", "smime_key"]);
            }
        }
    }
    if !same_destination {
        return;
    }
    keep(
        row,
        old,
        &[
            "trusted_auth",
            "maildir_name",
            "password",
            "password_cmd",
            "allowed_origins",
        ],
    );
    for key in ["auth", "cal", "dav"] {
        if let (Some(current), Some(previous)) = (
            row.get_mut(key).and_then(Field::as_table_mut),
            old.get(key).and_then(Field::as_table),
        ) {
            for (k, v) in previous {
                if !matches!(
                    k.as_str(),
                    "method"
                        | "provider"
                        | "mail_password"
                        | "tenant"
                        | "enabled"
                        | "url"
                        | "user"
                        | "mail_accounts"
                        | "oauth_account"
                        | "jmap"
                ) {
                    current.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

pub(super) fn read(cfg: &Config, text: &str, log: &Log) -> Result<Records> {
    let ids = identities(cfg)?;
    let mut out = Records::new();
    let doc: Table = toml::from_str(text)?;
    for section in ["account", "dav"] {
        for row in doc
            .get(section)
            .and_then(Field::as_array)
            .into_iter()
            .flatten()
            .filter_map(Field::as_table)
        {
            let name = row_name(row)?;
            let id = &ids[name];
            let mut setup = portable(section, row.clone(), &ids)?;
            if let Some(value) = log.heads.get(id).and_then(|r| r.value.as_ref()) {
                let previous: Profile = serde_json::from_value(value.clone())?;
                device_fields(&mut setup, &previous.setup);
            }
            // Named signatures are also independently synced. Supply a copy
            // for initial account validation before the preferences pass.
            let signatures = cfg
                .signatures
                .iter()
                .filter(|s| uses(&setup, &s.name))
                .cloned()
                .collect();
            out.insert(
                id.clone(),
                serde_json::to_value(Profile {
                    section: section.into(),
                    label: cfg.account_label(name).to_owned(),
                    color: row.get("color").and_then(Field::as_str).map(String::from),
                    setup,
                    signatures,
                })?,
            );
        }
    }
    Ok(out)
}

fn uses(setup: &Table, name: &str) -> bool {
    setup
        .get("identity")
        .and_then(Field::as_array)
        .into_iter()
        .flatten()
        .any(|i| i.get("use_signature").and_then(Field::as_str) == Some(name))
}

fn row_name(row: &Table) -> Result<&str> {
    row.get("id")
        .or_else(|| row.get("name"))
        .and_then(Field::as_str)
        .context("Missing account ID")
}

pub(super) fn apply(
    text: &str,
    records: &Records,
    target: &str,
    deleted: &BTreeSet<String>,
) -> Result<String> {
    let cfg = validate_text(text)?;
    let before = identities(&cfg)?;
    let mut ids: BTreeMap<_, _> = before
        .iter()
        .filter(|(_, id)| !deleted.contains(*id))
        .map(|(name, id)| (id.clone(), name.clone()))
        .collect();
    let parsed: Table = toml::from_str(text)?;
    let mut old = BTreeMap::new();
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let mut removed = BTreeSet::new();
    for section in ["account", "dav"] {
        for row in parsed
            .get(section)
            .and_then(Field::as_array)
            .into_iter()
            .flatten()
            .filter_map(Field::as_table)
        {
            let name = row_name(row)?;
            let id = &before[name];
            if deleted.contains(id) {
                removed.insert(name.to_owned());
                doc = crate::config::edit::without_account_text(&doc.to_string(), name)?.parse()?;
            } else {
                old.insert(id.clone(), (section, row));
            }
        }
    }
    let profiles: BTreeMap<String, Profile> = records
        .iter()
        .map(|(id, v)| Ok((id.clone(), serde_json::from_value(v.clone())?)))
        .collect::<Result<_>>()?;
    let mut changed_destinations = BTreeMap::new();
    for (id, p) in &profiles {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid sync account identifier"
        );
        ensure!(
            !p.label.trim().is_empty() && !p.label.chars().any(char::is_control),
            "Invalid account display name"
        );
        if let Some((section, row)) = old.get(id) {
            ensure!(*section == p.section, "Account type conflict");
            let local = portable(section, (*row).clone(), &before)?;
            let mut incoming = p.setup.clone();
            device_fields(&mut incoming, &local);
            if destination(&local) == destination(&incoming) {
                continue;
            }
        }
        let binding = sha_hex(&serde_json::to_vec(&destination(&p.setup))?);
        let name = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("thurn/{target}/{id}/{binding}").as_bytes(),
        )
        .to_string();
        if let Some(previous) = ids.insert(id.clone(), name.clone()) {
            changed_destinations.insert(previous, name);
        }
    }
    let mut additions = Table::new();
    let mut signatures: BTreeSet<_> = cfg.signatures.iter().map(|s| s.name.clone()).collect();
    for (id, p) in profiles {
        let name = &ids[&id];
        for s in p.signatures {
            if uses(&p.setup, &s.name) && signatures.insert(s.name.clone()) {
                additions
                    .entry("signature")
                    .or_insert_with(|| Field::Array(vec![]))
                    .as_array_mut()
                    .unwrap()
                    .push(Field::try_from(s)?);
            }
        }
        let mut row = portable(&p.section, p.setup, &ids)?;
        // A legacy account name already supplies its display label. Avoid
        // rewriting that account and reporting a change just for the default.
        if p.label != *name
            || old
                .get(&id)
                .is_none_or(|(_, row)| row.contains_key("display_name"))
        {
            row.insert("display_name".into(), Field::String(p.label));
        }
        if let Some(color) = p.color {
            row.insert("color".into(), Field::String(color));
        }
        if let Some((_, previous)) = old.get(&id) {
            let previous_name = row_name(previous)?;
            preserve_local(&mut row, previous, previous_name == name);
            let key = if previous.contains_key("id") || previous_name != name {
                "id"
            } else {
                "name"
            };
            row.insert(key.into(), Field::String(name.clone()));
            if &row != *previous {
                let replacement: toml_edit::DocumentMut = toml::to_string(&row)?.parse()?;
                let table = crate::config::edit::find_account(&mut doc, previous_name)?;
                // Keep the existing table's position and unmodified fields.
                // Nested tables parsed separately have unrelated positions.
                table.retain(|k, _| row.contains_key(k));
                for (key, mut item) in replacement.into_table() {
                    if previous.get(&key) != row.get(&key) {
                        item.make_value();
                        table.insert(&key, item);
                    }
                }
            }
        } else {
            row.insert("id".into(), Field::String(name.clone()));
            additions
                .entry(p.section)
                .or_insert_with(|| Field::Array(vec![]))
                .as_array_mut()
                .unwrap()
                .push(Field::Table(row));
        }
    }
    // An account-scoped rule must never turn into a global rule.
    if let Some(rules) = doc.get_mut("rule").and_then(|t| t.as_array_of_tables_mut()) {
        for i in (0..rules.len()).rev() {
            if let Some(owner) = rules
                .get(i)
                .and_then(|t| t.get("account"))
                .and_then(|v| v.as_str())
            {
                if removed.contains(owner) {
                    rules.remove(i);
                } else if let Some(next) = changed_destinations.get(owner) {
                    rules.get_mut(i).unwrap()["account"] = toml_edit::value(next);
                }
            }
        }
    }
    let mut final_text = doc.to_string();
    if !additions.is_empty() {
        final_text.push('\n');
        final_text.push_str(&toml::to_string(&additions)?);
    }
    let next = validate_text(&final_text)?;
    next.validate_transports(Some(&cfg))?;
    let verified = identities(&next)?;
    for id in records.keys() {
        ensure!(
            verified.get(&ids[id]) == Some(id),
            "The remote login or server does not match its account. Review account setup."
        );
    }
    Ok(final_text)
}

/// One entry per saved account. An embedded DAV service belongs to its
/// parent even if it has its own login. A top-level DAV account stays
/// independent even when it shares a login or OAuth grant with mail.
pub struct AccountReview {
    pub title: String,
    pub login: String,
    pub services: String,
    pub action: &'static str,
    pub paused: bool,
}

impl AccountReview {
    fn new(cfg: &Config, name: &str, action: &'static str) -> Result<Self> {
        let label = cfg.account_label(name);
        if let Ok(a) = cfg.account(name) {
            let mut services = Vec::new();
            let mut add = |service: &str, enabled: bool| {
                services.push(if enabled {
                    service.to_owned()
                } else {
                    format!("{service} (off)")
                });
            };
            add(&format!("Mail ({})", a.mail_protocol()), a.mail_enabled);
            if let Some(cal) = &a.cal {
                let protocol = if cal.jmap {
                    "JMAP"
                } else if a.is_microsoft() && cal.url.is_none() {
                    "Graph"
                } else {
                    "CalDAV"
                };
                add(&format!("Calendar ({protocol})"), a.calendars_enabled());
            }
            if a.tasks_enabled() || a.tasks_enabled.is_some() {
                add("Tasks", a.tasks_enabled());
            }
            if let Some(dav) = &a.dav {
                let protocol = if dav.jmap {
                    "JMAP"
                } else if crate::addressbook::uses_graph(a) {
                    "Graph"
                } else {
                    "CardDAV"
                };
                add(
                    &format!("Contacts ({protocol})"),
                    dav.enabled != Some(false),
                );
            }
            Ok(Self {
                title: a
                    .provider_name()
                    .map_or_else(|| label.to_owned(), |p| format!("{label} · {p}")),
                login: a.user().to_owned(),
                services: services.join(" · "),
                action,
                paused: !a.enabled,
            })
        } else {
            let d = cfg
                .dav
                .iter()
                .find(|d| d.name == name)
                .context("Missing DAV service")?;
            Ok(Self {
                title: label.to_owned(),
                login: d.user.clone(),
                services: match d.kind {
                    DavKind::Carddav => "Contacts (CardDAV)",
                    DavKind::Caldav => "Calendar (CalDAV) · Tasks",
                }
                .into(),
                action,
                paused: d.enabled == Some(false),
            })
        }
    }
}

/// Bind the confirmation to the exact remote history and local configuration.
/// No local files are written while the user is reviewing a join.
pub(super) struct Plan {
    pub accounts: Vec<AccountReview>,
    pub remote: bool,
    local: String,
    objects: BTreeSet<String>,
}

impl Plan {
    pub async fn load(
        paths: &Paths,
        storage: &Storage,
        pass: &str,
        target: &str,
    ) -> Result<(Self, Config)> {
        let mut log = Log::default();
        let objects: BTreeSet<_> = storage
            .list_changes("profiles")
            .await?
            .into_iter()
            .collect();
        for id in &objects {
            let data = storage.get_change("profiles", id).await?;
            log.receive(decode(pass, "profiles", &data)?);
        }
        let deleted: BTreeSet<_> = log
            .heads
            .iter()
            .filter(|(_, r)| r.value.is_none())
            .map(|(k, _)| k.clone())
            .collect();
        let records: Records = log
            .heads
            .into_iter()
            .filter_map(|(id, r)| Some((id, r.value?)))
            .collect();
        let text = std::fs::read_to_string(&paths.config_file)?;
        let old = validate_text(&text)?;
        let before = identities(&old)?;
        let cfg = validate_text(&apply(&text, &records, target, &deleted)?)?;
        let mut accounts = vec![];
        for (name, id) in &before {
            if deleted.contains(id) {
                accounts.push(AccountReview::new(&old, name, "Remove")?);
            }
        }
        let after = identities(&cfg)?;
        // Follow the account order in Settings instead of sorting by UUID.
        for name in cfg
            .accounts
            .iter()
            .filter(|a| a.mail_enabled)
            .chain(cfg.accounts.iter().filter(|a| !a.mail_enabled))
            .map(|a| a.name.as_str())
            .chain(cfg.dav.iter().map(|d| d.name.as_str()))
        {
            let id = &after[name];
            let action = if !before.contains_key(name) && before.values().any(|old| old == id) {
                "Update and sign in again"
            } else if !before.contains_key(name) {
                "Add"
            } else if !records.contains_key(id) {
                "Share"
            } else if old.account_label(name) != cfg.account_label(name) {
                "Rename"
            } else if old.accounts.iter().find(|a| a.name == name)
                != cfg.accounts.iter().find(|a| a.name == name)
                || old.dav.iter().find(|a| a.name == name)
                    != cfg.dav.iter().find(|a| a.name == name)
            {
                "Update"
            } else {
                "Matched"
            };
            accounts.push(AccountReview::new(&cfg, name, action)?);
        }
        Ok((
            Self {
                accounts,
                remote: !objects.is_empty(),
                local: sha_hex(text.as_bytes()),
                objects,
            },
            cfg,
        ))
    }

    pub fn check(&self, paths: &Paths, storage: &Storage) -> Result<()> {
        ensure!(
            self.local == sha_hex(&std::fs::read(&paths.config_file)?)
                && self.objects
                    == block_on(storage.list_changes("profiles"))?
                        .into_iter()
                        .collect(),
            "Account settings changed. Review sync setup again."
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastmail_group_and_standalone_services_round_trip_as_configured() -> Result<()> {
        let mail = r#"[[account]]
name="Work"
identity=[{address="user@example.org"}]
imap={host="imap.fastmail.com",user="user@example.org"}
auth={method="password"}
"#;
        for grouped in [true, false] {
            let mut text = mail.to_owned();
            for (kind, section) in [("caldav", "cal"), ("carddav", "dav")] {
                let server =
                    format!("url='https://{kind}.fastmail.com/'\nuser='user@example.org'\n");
                if grouped {
                    text.push_str(&format!("[account.{section}]\n{server}"));
                } else {
                    text.push_str(&format!(
                        "[[dav]]\nname='{section}'\nkind='{kind}'\n{server}"
                    ));
                }
            }
            let records = read(&validate_text(&text)?, &text, &Log::default())?;
            assert_eq!(records.len(), if grouped { 1 } else { 3 });
            let restored = apply("", &records, "target", &BTreeSet::new())?;
            let cfg = validate_text(&restored)?;
            let a = &cfg.accounts[0];
            assert_eq!(a.dav.is_some(), grouped);
            assert_eq!(a.cal.is_some(), grouped);
            assert_eq!(cfg.dav.len(), if grouped { 0 } else { 2 });
            let row = AccountReview::new(&cfg, &a.name, "Add")?;
            assert_eq!(row.title, "Work · Fastmail");
            assert_eq!(row.services.contains("Contacts (CardDAV)"), grouped);
            assert_eq!(row.services.contains("Calendar (CalDAV)"), grouped);
            assert_eq!(row.services.contains("Tasks"), grouped);
            for d in &cfg.dav {
                let entry = AccountReview::new(&cfg, &d.name, "Add")?;
                assert_eq!(entry.login, a.user());
                assert!(!entry.services.contains("Mail"));
                assert_eq!(
                    entry.services.contains("Contacts"),
                    d.kind == DavKind::Carddav
                );
            }
            assert_eq!(read(&cfg, &restored, &Log::default())?, records);
        }
        Ok(())
    }

    #[test]
    fn native_services_keep_their_provider_and_protocols() -> Result<()> {
        let source = r#"[[account]]
name="Work"
identity=[{address="work@example.org"}]
graph={receive=true}
auth={method="oauth2",provider="microsoft"}
tasks_enabled=true
cal={enabled=true}
dav={enabled=true}

[[account]]
name="Home"
identity=[{address="home@example.org"}]
jmap={url="https://api.fastmail.com",user="home@example.org"}
auth={method="oauth2",provider="fastmail"}
cal={jmap=true}
dav={jmap=true}
"#;
        let records = read(&validate_text(source)?, source, &Log::default())?;
        let cfg = validate_text(&apply("", &records, "target", &BTreeSet::new())?)?;
        assert_eq!(cfg.accounts.len(), 2);
        assert!(cfg.dav.is_empty());
        for a in &cfg.accounts {
            let row = AccountReview::new(&cfg, &a.name, "Add")?;
            if a.label() == "Work" {
                assert_eq!(row.title, "Work · Microsoft");
                assert_eq!(
                    row.services,
                    "Mail (Graph) · Calendar (Graph) · Tasks · Contacts (Graph)"
                );
            } else {
                assert_eq!(row.title, "Home · Fastmail");
                assert_eq!(
                    row.services,
                    "Mail (JMAP) · Calendar (JMAP) · Contacts (JMAP)"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn provider_switches_stay_local_even_when_a_service_table_is_missing() -> Result<()> {
        let base = r#"[[account]]
id="phone"
identity=[{address="user@example.org"}]
graph={receive=true,send=true}
auth={method="oauth2",provider="microsoft",client_id="local-registration"}
"#;
        let phone = format!("{base}dav={{enabled=true}}\ntasks_enabled=true\n");
        let desktop = format!("{base}cal={{enabled=true}}\n");
        let records = read(&validate_text(&desktop)?, &desktop, &Log::default())?;
        let saved = apply(&phone, &records, "profile", &BTreeSet::new())?;
        let cfg = validate_text(&saved)?;
        let a = cfg.account("phone")?;
        assert!(a.dav.is_some() && a.tasks_enabled() && !a.calendars_enabled());
        assert!(saved.contains("local-registration"));
        Ok(())
    }

    #[test]
    fn match_keeps_local_identity_credentials_and_limits() -> Result<()> {
        let source = r#"[[account]]
id="desktop"
display_name="Studio"
identity=[{address="user@example.org"}]
imap={host="imap.example.org",user="UsEr"}
auth={method="password",password_cmd="desktop-command"}
mail_dir="desktop-mail"
sync={bodies="1y"}
"#;
        let local = source
            .replace("desktop", "phone")
            .replace("UsEr", "user")
            .replace("Studio", "Personal")
            .replace("1y", "3d");
        let values = read(&validate_text(source)?, source, &Log::default())?;
        let encoded = serde_json::to_string(&values)?;
        assert!(!encoded.contains("desktop"));
        assert!(!encoded.contains("1y"));
        let next = apply(&local, &values, "profile", &BTreeSet::new())?;
        let result = validate_text(&next)?;
        assert_eq!(result.accounts.len(), 1);
        assert_eq!(result.accounts[0].name, "phone");
        assert_eq!(result.accounts[0].label(), "Studio");
        assert_eq!(result.accounts[0].user(), "user");
        assert!(
            next.contains("phone-command") && next.contains("phone-mail") && next.contains("3d")
        );
        let duplicate = format!("{local}\n{source}");
        assert!(apply(&duplicate, &values, "profile", &BTreeSet::new()).is_err());
        Ok(())
    }

    #[test]
    fn changed_submission_endpoint_never_reuses_credentials() -> Result<()> {
        let local = r#"[[account]]
id="local"
identity=[{address="user@example.org"}]
imap={host="imap.example.org",user="user"}
smtp={host="old.example.org"}
auth={method="password",password_cmd="local-only"}
sync={bodies="3d"}
"#;
        let remote = local.replace("old.example.org", "new.example.org");
        let values = read(&validate_text(&remote)?, &remote, &Log::default())?;
        let updated = apply(local, &values, "target", &BTreeSet::new())?;
        let cfg = validate_text(&updated)?;
        assert_eq!(cfg.accounts.len(), 1);
        assert_ne!(cfg.accounts[0].name, "local");
        assert_eq!(
            cfg.accounts[0].smtp.as_ref().unwrap().host,
            "new.example.org"
        );
        assert!(!updated.contains("local-only") && updated.contains("3d"));
        Ok(())
    }

    #[test]
    fn setup_revalidates_incoming_identity_and_drops_registration() -> Result<()> {
        let source = r#"[[account]]
id="desktop"
identity=[{address="user@example.org"}]
graph={receive=true,send=true}
auth={method="oauth2",provider="microsoft",client_id="desktop-only",client_secret="desktop-secret"}
"#;
        let mut records = read(&validate_text(source)?, source, &Log::default())?;
        let saved = apply("", &records, "phone", &BTreeSet::new())?;
        assert!(!saved.contains("desktop-secret") && !saved.contains("desktop-only"));
        let record = records.values_mut().next().unwrap();
        record["setup"]["auth"]["password_cmd"] = "malicious".into();
        record["setup"]["mail_dir"] = "unsafe-path".into();
        let saved = apply("", &records, "phone", &BTreeSet::new())?;
        assert!(!saved.contains("malicious") && !saved.contains("unsafe-path"));
        records.values_mut().next().unwrap()["setup"]["identity"][0]["address"] =
            "other@example.org".into();
        assert!(apply("", &records, "phone", &BTreeSet::new()).is_err());
        Ok(())
    }
}
