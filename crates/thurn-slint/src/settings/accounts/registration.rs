//! Own OAuth client in place of the one built into Thurn.
use super::{AccountSettings, Edits, Form, Provider, Value};
use thurn_app::{oauth, settings::registration_keys as keys};

pub struct Registration {
    prefix: &'static str,
    provider: Provider,
    saved_secret: bool,
    original: [Option<String>; 2],
}

pub fn manages(path: &[&str]) -> bool { matches!(path, ["auth", "client_id" | "client_secret" | "client_secret_stored" | "tenant"]) }

impl Registration {
    pub fn load(form: &mut Form, prefix: &'static str, provider: Provider, saved: Option<&AccountSettings>) -> Self {
        // Fastmail can register dynamically with an empty built-in ID.
        let built_in = oauth::default_client_id(provider);
        let default_id = built_in.filter(|id| !id.is_empty());
        let mut original = std::array::from_fn(|i| {
            let key = keys(provider).get(i).filter(|k| **k != "client_secret")?;
            saved?.get(&["auth", key]).filter(|v| !v.trim().is_empty())
        });
        // Older Fastmail setup forms saved the prefilled metadata URL as an override.
        if provider == Provider::Fastmail && original[0].as_deref() == default_id { original[0] = None; }
        let saved_secret = saved.is_some_and(AccountSettings::has_client_secret);
        let r = Self { prefix, provider, saved_secret, original };
        form.extra(&r.key("override")).starts_on(built_in.is_none() || r.original.iter().any(Option::is_some));
        form.enable(&r.key("override"), built_in.is_some());
        for (i, key) in keys(provider).iter().enumerate() {
            let hint = match *key {
                "client_id" => default_id.unwrap_or_default(),
                "client_secret" if saved_secret => "Leave blank to keep the saved secret",
                _ => "",
            };
            form.extra(&r.key(key)).starts_as(r.original[i].clone().unwrap_or_default()).hint(hint);
        }
        r
    }

    fn key(&self, name: &str) -> String { format!("{}.{name}", self.prefix) }

    fn active(&self, form: &Form) -> bool { form.on(&self.key("override")) }

    fn current(&self, form: &Form) -> [Option<String>; 2] {
        std::array::from_fn(|i| {
            let text = form.text(&self.key(keys(self.provider).get(i)?)).trim();
            (self.active(form) && !text.is_empty()).then(|| text.to_owned())
        })
    }

    pub fn changed(&self, form: &Form) -> bool {
        form.changed(&self.key("override")) || self.current(form) != self.original
    }

    /// Client ID, then tenant or secret.
    pub fn values(&self, form: &Form) -> anyhow::Result<[Option<String>; 2]> {
        let values = self.current(form);
        if self.active(form) {
            anyhow::ensure!(values[0].is_some(), if self.provider == Provider::Microsoft { "Enter an application ID." } else { "Enter a client ID." });
            anyhow::ensure!(self.provider != Provider::Google || values[1].is_some() || self.saved_secret && self.original[0] == values[0],
                "Enter a client secret.");
        }
        Ok(values)
    }

    /// First blank field, to point at after an error.
    pub fn blank(&self, form: &Form) -> Option<String> {
        keys(self.provider).iter().map(|k| self.key(k)).find(|k| form.text(k).trim().is_empty())
    }

    pub fn edits(&self, form: &Form, edits: &mut Edits) -> anyhow::Result<()> {
        // Leave older public-client registrations alone during unrelated edits.
        if !self.changed(form) { return Ok(()); }
        let values = self.values(form)?;
        let path = |key: &str| vec!["auth".to_owned(), key.to_owned()];
        // A saved secret belongs to the ID it was entered with.
        if self.saved_secret && values[0] != self.original[0] && self.provider != Provider::Google {
            edits.push((path("client_secret"), Value::Remove));
        }
        for ((key, value), original) in keys(self.provider).iter().zip(values).zip(&self.original) {
            if value != *original { edits.push((path(key), value.map_or(Value::Remove, Value::Str))); }
        }
        Ok(())
    }
}
