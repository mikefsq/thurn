//! Own OAuth client in place of the one built into Thurn.
use super::{AccountSettings, Edits, Form, Provider};
use thurn_app::{accounts::ClientRegistration, settings::registration_keys as keys};

pub struct Registration {
    prefix: &'static str,
    client: ClientRegistration,
}

pub fn manages(path: &[&str]) -> bool { matches!(path, ["auth", "client_id" | "client_secret" | "client_secret_stored" | "tenant"]) }

impl Registration {
    pub fn load(form: &mut Form, prefix: &'static str, provider: Provider, saved: Option<&AccountSettings>) -> Self {
        let r = Self { prefix, client: ClientRegistration::load(provider, saved) };
        form.extra(&r.key("override")).starts_on(r.client.initially_active());
        form.enable(&r.key("override"), !r.client.required);
        for (i, key) in keys(provider).iter().enumerate() {
            let hint = match *key {
                "client_id" => r.client.default_id.unwrap_or_default(),
                "client_secret" if r.client.saved_secret => "Leave blank to keep the saved secret",
                _ => "",
            };
            form.extra(&r.key(key)).starts_as(r.client.original[i].clone().unwrap_or_default()).hint(hint);
        }
        r
    }

    fn key(&self, name: &str) -> String { format!("{}.{name}", self.prefix) }

    fn active(&self, form: &Form) -> bool { form.on(&self.key("override")) }

    fn current(&self, form: &Form) -> [Option<String>; 2] {
        std::array::from_fn(|i| {
            let text = form.text(&self.key(keys(self.client.provider).get(i)?)).trim();
            (self.active(form) && !text.is_empty()).then(|| text.to_owned())
        })
    }

    pub fn changed(&self, form: &Form) -> bool {
        self.client.changed(self.active(form), &self.current(form))
    }

    /// Client ID, then tenant or secret.
    pub fn values(&self, form: &Form) -> anyhow::Result<[Option<String>; 2]> {
        self.client.values(self.active(form), self.current(form))
    }

    /// First blank field, to point at after an error.
    pub fn blank(&self, form: &Form) -> Option<String> {
        keys(self.client.provider).iter().map(|k| self.key(k)).find(|k| form.text(k).trim().is_empty())
    }

    pub fn edits(&self, form: &Form, edits: &mut Edits) -> anyhow::Result<()> {
        self.client.append(self.active(form), self.current(form), edits)
    }
}
