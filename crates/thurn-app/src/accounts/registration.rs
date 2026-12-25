//! Provider-specific OAuth overrides. Never put a stored secret back into a form.
use super::{AccountSettings, Value};
use crate::{config::Provider, oauth, settings::registration_keys as keys};
use anyhow::{Result, ensure};

type Fields = [Option<String>; 2];

pub struct ClientRegistration {
    pub provider: Provider,
    pub original: Fields,
    pub saved_secret: bool,
    pub required: bool,
    pub default_id: Option<&'static str>,
}

impl ClientRegistration {
    pub fn load(provider: Provider, saved: Option<&AccountSettings>) -> Self {
        // An empty built-in ID is valid for dynamic Fastmail registration.
        let built_in = oauth::default_client_id(provider);
        let default_id = built_in.filter(|id| !id.is_empty());
        let mut original = std::array::from_fn(|i| {
            let key = keys(provider).get(i).filter(|k| **k != "client_secret")?;
            saved?.get(&["auth", key]).filter(|v| !v.trim().is_empty())
        });
        // Older Fastmail forms saved the prefilled metadata URL as an override.
        if provider == Provider::Fastmail && original[0].as_deref() == default_id {
            original[0] = None;
        }
        let saved_secret = saved.is_some_and(AccountSettings::has_client_secret);
        Self {
            provider,
            original,
            saved_secret,
            required: built_in.is_none(),
            default_id,
        }
    }

    pub fn initially_active(&self) -> bool {
        self.required || self.original.iter().any(Option::is_some)
    }

    pub fn changed(&self, active: bool, values: &Fields) -> bool {
        active != self.initially_active() || active && values != &self.original
    }

    /// Client ID and optional tenant or secret. Disabled overrides discard hidden input.
    pub fn values(&self, active: bool, values: Fields) -> Result<Fields> {
        if !active {
            return Ok([None, None]);
        }
        ensure!(
            values[0].is_some(),
            if self.provider == Provider::Microsoft {
                "Enter an application ID."
            } else {
                "Enter a client ID."
            }
        );
        ensure!(
            self.provider != Provider::Google
                || values[1].is_some()
                || self.saved_secret && self.original[0] == values[0],
            "Enter a client secret."
        );
        Ok(values)
    }

    pub fn append(
        &self,
        active: bool,
        input: Fields,
        edits: &mut Vec<(Vec<String>, Value)>,
    ) -> Result<()> {
        // Older public-client registrations may remain until the user edits them.
        if !self.changed(active, &input) {
            return Ok(());
        }
        let values = self.values(active, input)?;
        let path = |key: &str| vec!["auth".to_owned(), key.to_owned()];
        if self.saved_secret && values[0] != self.original[0] && self.provider != Provider::Google {
            edits.push((path("client_secret"), Value::Remove));
        }
        for ((key, value), original) in keys(self.provider).iter().zip(values).zip(&self.original) {
            if value != *original {
                edits.push((path(key), value.map_or(Value::Remove, Value::Str)));
            }
        }
        Ok(())
    }
}

#[test]
fn a_saved_secret_belongs_to_its_original_client() -> Result<()> {
    let mut registration = ClientRegistration::load(Provider::Google, None);
    registration.original[0] = Some("original".into());
    registration.saved_secret = true;
    let mut edits = vec![];
    registration.append(true, registration.original.clone(), &mut edits)?;
    assert!(edits.is_empty());
    assert!(
        registration
            .append(true, [Some("other".into()), None], &mut edits)
            .is_err()
    );
    assert!(edits.is_empty());
    registration.append(
        false,
        [Some("hidden".into()), Some("hidden".into())],
        &mut edits,
    )?;
    // apply_edits resets the saved secret when the client ID is removed.
    assert_eq!(
        edits,
        vec![(vec!["auth".into(), "client_id".into()], Value::Remove)]
    );
    edits.clear();
    registration.append(
        true,
        [Some("other".into()), Some("replacement".into())],
        &mut edits,
    )?;
    assert_eq!(
        edits,
        vec![
            (
                vec!["auth".into(), "client_id".into()],
                Value::Str("other".into())
            ),
            (
                vec!["auth".into(), "client_secret".into()],
                Value::Str("replacement".into())
            ),
        ]
    );
    Ok(())
}
