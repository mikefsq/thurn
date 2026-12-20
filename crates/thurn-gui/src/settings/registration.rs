//! Provider-specific OAuth overrides for account setup and sign-in settings.
use super::{Settings, Value, accounts};
use gtk::prelude::*;
use thurn_core::{config::Provider, oauth};

fn keys(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Microsoft => &["client_id", "tenant"],
        Provider::Google => &["client_id", "client_secret"],
        Provider::Fastmail => &["client_id"],
    }
}

pub(super) struct OAuthRegistration {
    pub toggle: gtk::CheckButton,
    provider: Provider,
    entries: Vec<gtk::Entry>,
    saved_secret: bool,
    initially_active: bool,
    original: [Option<String>; 2],
}

impl OAuthRegistration {
    pub fn attach(
        grid: &gtk::Grid,
        row: i32,
        provider: Provider,
        saved: Option<&accounts::AccountSettings>,
    ) -> Self {
        // Fastmail can register dynamically with an empty built-in ID.
        let default_id = oauth::default_client_id(provider);
        let required = default_id.is_none();
        let default_id = default_id.filter(|v| !v.is_empty());
        let mut original = std::array::from_fn(|i| {
            let key = keys(provider).get(i)?;
            if *key == "client_secret" { return None; }
            saved?.get(&["auth", key]).filter(|v| !v.trim().is_empty())
        });
        // Older Fastmail setup forms saved the prefilled metadata URL as an override.
        if provider == Provider::Fastmail && original[0].as_deref() == default_id {
            original[0] = None;
        }
        let saved_secret = saved.is_some_and(accounts::AccountSettings::has_client_secret);
        let toggle = gtk::CheckButton::with_label("Override OAuth registration");
        let initially_active = required || original.iter().any(Option::is_some);
        toggle.set_active(initially_active);
        toggle.set_sensitive(!required);
        if required {
            toggle.set_tooltip_text(Some(
                "This build has no built-in OAuth registration for this provider.",
            ));
        }
        grid.attach(&toggle, 1, row, 1, 1);

        let mut widgets = Vec::<gtk::Widget>::new();
        let id_label = match provider {
            Provider::Microsoft => "Application ID",
            Provider::Google => "Client ID",
            Provider::Fastmail => "Client ID or metadata URL",
        };
        let entries = keys(provider)
            .iter()
            .enumerate()
            .map(|(i, key)| {
                let (title, hint) = match *key {
                    "tenant" => ("Tenant", "common (default), organizations, or a tenant ID"),
                    "client_secret" if saved_secret => ("Client secret", "Leave blank to keep the saved secret"),
                    "client_secret" => ("Client secret", "client secret"),
                    _ => (id_label, default_id.unwrap_or(id_label)),
                };
                let label = Settings::field_label(title);
                let entry = gtk::Entry::builder()
                    .hexpand(true)
                    .visibility(*key != "client_secret")
                    .placeholder_text(hint)
                    .text(original[i].as_deref().unwrap_or_default())
                    .build();
                label.set_mnemonic_widget(Some(&entry));
                grid.attach(&label, 0, row + 1 + i as i32, 1, 1);
                grid.attach(&entry, 1, row + 1 + i as i32, 1, 1);
                widgets.push(label.upcast());
                widgets.push(entry.clone().upcast());
                entry
            })
            .collect();
        let update = move |check: &gtk::CheckButton| {
            for widget in &widgets {
                widget.set_visible(check.get_visible() && check.is_active());
            }
        };
        update(&toggle);
        toggle.connect_toggled(update.clone());
        toggle.connect_visible_notify(update);
        Self {
            toggle,
            provider,
            saved_secret,
            initially_active,
            entries,
            original,
        }
    }

    pub fn manages(path: &[String]) -> bool {
        matches!(path, [section, key] if section == "auth" && matches!(key.as_str(), "client_id" | "client_secret" | "client_secret_stored" | "tenant"))
    }

    fn current(&self) -> [Option<String>; 2] {
        std::array::from_fn(|i| {
            let text = self.entries.get(i)?.text();
            (self.toggle.is_active() && !text.trim().is_empty()).then(|| text.trim().to_owned())
        })
    }

    pub fn changed(&self) -> bool {
        self.toggle.is_active() != self.initially_active || self.current() != self.original
    }

    pub(super) fn setup_values(&self, feedback: &super::setup::Feedback) -> anyhow::Result<[Option<String>; 2]> {
        self.values().inspect_err(|error| {
            if let Some(entry) = self.entries.iter().find(|entry| entry.text().trim().is_empty()) {
                feedback.show(entry, &error.to_string());
            }
        })
    }

    pub fn values(&self) -> anyhow::Result<[Option<String>; 2]> {
        let values = self.current();
        if self.toggle.is_active() {
            if self.provider == Provider::Microsoft {
                anyhow::ensure!(values[0].is_some(), "Enter an application ID.");
            } else {
                anyhow::ensure!(values[0].is_some(), "Enter a client ID.");
            }
            anyhow::ensure!(
                self.provider != Provider::Google || values[1].is_some()
                    || (self.saved_secret && self.original[0] == values[0]),
                "Enter a client secret."
            );
        }
        Ok(values)
    }

    pub fn append_edits(&self, edits: &mut Vec<(Vec<String>, Value)>) -> anyhow::Result<()> {
        // Leave older public-client registrations alone during unrelated edits.
        if !self.changed() {
            return Ok(());
        }
        let values = self.values()?;
        // Never carry a previous registration's secret over to a different ID.
        if self.saved_secret && values[0] != self.original[0] && self.provider != Provider::Google {
            edits.push((vec!["auth".into(), "client_secret".into()], Value::Remove));
        }
        for (i, key) in keys(self.provider).iter().enumerate() {
            let value = values[i].clone();
            if value != self.original[i] {
                edits.push((
                    vec!["auth".into(), (*key).into()],
                    value.map_or(Value::Remove, Value::Str),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
fn check_initial_override(form: &OAuthRegistration) -> anyhow::Result<()> {
    let required = oauth::default_client_id(form.provider).is_none();
    assert_eq!(form.toggle.is_active(), required);
    assert_eq!(form.toggle.is_sensitive(), !required);
    assert!(!form.changed());
    let mut edits = Vec::new();
    form.append_edits(&mut edits)?;
    assert!(edits.is_empty());
    for entry in &form.entries {
        assert_eq!(entry.get_visible(), required);
        assert!(entry.text().is_empty());
        assert!(entry.is_sensitive());
    }
    if required {
        assert!(form.values().is_err());
    } else {
        assert_eq!(form.values()?, [None, None]);
        form.toggle.set_active(true);
        assert!(form.changed());
    }
    assert!(form.entries.iter().all(|e| e.get_visible()));
    Ok(())
}

#[test]
#[ignore = "requires a GTK display"]
fn oauth_registration_override() -> anyhow::Result<()> {
    gtk::init()?;
    let grid = gtk::Grid::new();
    let form = OAuthRegistration::attach(&grid, 1, Provider::Microsoft, None);
    check_initial_override(&form)?;
    assert_eq!(
        form.entries[0].placeholder_text().as_deref(),
        Some(oauth::default_client_id(Provider::Microsoft).unwrap_or("Application ID"))
    );
    assert_eq!(
        form.entries[1].placeholder_text().as_deref(),
        Some("common (default), organizations, or a tenant ID")
    );
    assert!(form.values().is_err());
    form.entries[0].set_text("custom-id");
    assert_eq!(form.values()?, [Some("custom-id".into()), None]);
    let mut edits = Vec::new();
    form.append_edits(&mut edits)?;
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].0, ["auth", "client_id"]);
    form.entries[1].set_text("organizations");
    form.toggle.set_visible(false);
    assert!(form.entries.iter().all(|e| !e.get_visible()));
    form.toggle.set_visible(true);
    assert!(form.entries.iter().all(|e| e.get_visible()));
    edits.clear();
    form.append_edits(&mut edits)?;
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[1].0, ["auth", "tenant"]);
    assert_eq!(edits[1].1, Value::Str("organizations".into()));
    let saved = form.values()?;
    if form.toggle.is_sensitive() {
        form.toggle.set_active(false);
        assert!(!form.changed());
        assert_eq!(form.values()?, [None, None]);
    }

    let dir = std::env::temp_dir().join(format!(
        "thurn-ms-override-{}",
        gtk::glib::uuid_string_random()
    ));
    std::fs::create_dir(&dir)?;
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"[[account]]
name = "work"
[account.auth]
method = "oauth2"
provider = "microsoft"
client_id = "custom-id"
tenant = "organizations"
client_secret = "old-secret"
"#,
    )?;
    let settings = accounts::AccountSettings::read(&path, "work")?;
    let existing = OAuthRegistration::attach(&gtk::Grid::new(), 1, Provider::Google, Some(&settings));
    assert!(existing.entries[1].text().is_empty());
    assert!(!gtk::prelude::EntryExt::is_visible(&existing.entries[1]));
    assert!(!existing.changed());
    assert_eq!(existing.values()?, [Some("custom-id".into()), None]);
    existing.entries[0].set_text("another-id");
    assert!(existing.values().is_err());
    existing.entries[1].set_text("replacement");
    assert!(existing.values().is_ok());
    check_fastmail_overrides(&path)?;
    // Account updates also leave a config lock in this private fixture.
    std::fs::remove_dir_all(dir)?;
    let restored =
        OAuthRegistration::attach(&gtk::Grid::new(), 1, Provider::Microsoft, Some(&settings));
    assert!(restored.toggle.is_active());
    assert_eq!(restored.toggle.is_sensitive(), form.toggle.is_sensitive());
    assert_eq!(restored.values()?, saved);
    assert!(!restored.changed());
    edits.clear();
    restored.append_edits(&mut edits)?;
    assert!(edits.is_empty());
    restored.entries[0].set_text("replacement-id");
    restored.append_edits(&mut edits)?;
    assert_eq!(edits.len(), 2);
    assert!(
        edits
            .iter()
            .any(|(path, value)| path == &["auth", "client_secret"] && *value == Value::Remove)
    );
    if restored.toggle.is_sensitive() {
        edits.clear();
        restored.toggle.set_active(false);
        restored.append_edits(&mut edits)?;
        assert_eq!(edits.len(), 3);
        assert!(edits.iter().all(|(_, edit)| *edit == Value::Remove));
    } else {
        restored.entries[0].set_text("");
        assert!(restored.values().is_err());
    }

    let google = OAuthRegistration::attach(&grid, 6, Provider::Google, None);
    check_initial_override(&google)?;
    assert_eq!(
        google.entries[1].placeholder_text().as_deref(),
        Some("client secret")
    );
    google.entries[0].set_text("google-id");
    assert!(google.values().is_err());
    google.entries[1].set_text("google-secret");
    edits.clear();
    google.append_edits(&mut edits)?;
    assert_eq!(edits.len(), 2);
    assert!(edits.iter().all(|(key, _)| key[1] != "tenant"));
    Ok(())
}

#[cfg(test)]
fn check_fastmail_overrides(path: &std::path::Path) -> anyhow::Result<()> {
    let grid = gtk::Grid::new();
    let form = OAuthRegistration::attach(&grid, 0, Provider::Fastmail, None);
    assert!(form.toggle.is_sensitive());
    assert_eq!(form.entries.len(), 1);
    let entry = &form.entries[0];
    assert!(!form.toggle.is_active() && !entry.get_visible());
    assert_eq!(form.values()?, [None, None]);
    form.toggle.set_active(true);
    assert!(entry.get_visible() && entry.text().is_empty());
    assert!(form.values().is_err());
    entry.set_text(" custom-id ");
    assert_eq!(form.values()?, [Some("custom-id".into()), None]);
    form.toggle.set_visible(false);
    assert!(!entry.get_visible());
    form.toggle.set_visible(true);
    assert!(entry.get_visible());
    form.toggle.set_active(false);
    assert!(!entry.get_visible());
    assert_eq!(form.values()?, [None, None]);

    for jmap in [false, true] {
        for id in [None, Some(oauth::fastmail_client_id()), Some("custom-id")] {
            std::fs::write(path, "")?;
            let mut spec = accounts::Spec {
                name: "mail".into(),
                email: "mail@example.org".into(),
                jmap_url: jmap.then(|| "https://api.fastmail.com".into()),
                ..Default::default()
            };
            spec.apply_preset(accounts::Preset::Fastmail, id.map(str::to_owned))?;
            let config = accounts::add(path, &spec)?;
            let name = &config.accounts[0].name;
            let settings = accounts::AccountSettings::read(path, name)?;
            let restored = OAuthRegistration::attach(
                &gtk::Grid::new(),
                0,
                Provider::Fastmail,
                Some(&settings),
            );
            let custom = id == Some("custom-id");
            assert_eq!(restored.toggle.is_active(), custom);
            assert_eq!(restored.entries[0].get_visible(), custom);
            assert!(!restored.changed());
            restored.toggle.set_active(false);
            let mut edits = Vec::new();
            restored.append_edits(&mut edits)?;
            if custom {
                assert_eq!(edits.len(), 1);
                assert_eq!(edits[0].0, ["auth", "client_id"]);
                assert_eq!(edits[0].1, Value::Remove);
            } else {
                assert!(edits.is_empty());
            }
        }
    }
    Ok(())
}
