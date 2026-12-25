//! Convert account form values to a validated specification without consulting widgets.
use super::{Preset, PresetServices, Spec, valid_mailbox};
use crate::config::Provider;

#[derive(Clone, Copy, Default, PartialEq)]
pub enum AccountKind {
    #[default]
    Imap,
    Jmap,
    Preset(Preset),
}

#[derive(Default)]
pub struct AccountInput {
    pub kind: AccountKind,
    pub label: String,
    pub name: String,
    pub email: String,
    pub apple: String,
    pub password: String,
    pub mail: bool,
    pub tasks: bool,
    pub scan: bool,
    pub imap: String,
    pub smtp: String,
    pub jmap_url: String,
    pub carddav: String,
    pub caldav: String,
    pub fast_jmap: bool,
    pub fast_oauth: bool,
    pub google_oauth: bool,
    pub api_token: bool,
    pub smtp_submission: bool,
    pub graph_send: bool,
    pub graph_receive: bool,
    pub contacts: bool,
    pub calendars: bool,
    pub native_contacts: bool,
    pub native_calendars: bool,
    pub sources: Vec<String>,
}

pub type InputError = (Option<String>, String);

fn optional(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

impl AccountInput {
    /// Ask for an override only for the active OAuth provider, after basic validation.
    pub fn build(
        self,
        registration: impl FnOnce(Provider) -> Result<[Option<String>; 2], InputError>,
    ) -> Result<Spec, InputError> {
        let blame = |field: &str, message: &str| Err((Some(field.into()), message.into()));
        let preset = match self.kind {
            AccountKind::Preset(p) => Some(p),
            _ => None,
        };
        let fast = preset == Some(Preset::Fastmail);
        let google = preset == Some(Preset::Google);
        let jmap = self.kind == AccountKind::Jmap || fast && self.fast_jmap;
        let token = jmap
            && if fast {
                !self.fast_oauth
            } else {
                self.api_token
            };
        let apple_only = preset == Some(Preset::ICloud) && !self.mail;
        let apple = optional(&self.apple);
        let email = if apple_only {
            apple.as_deref().unwrap_or(self.email.trim())
        } else {
            self.email.trim()
        };
        let oauth = match preset {
            Some(Preset::Microsoft) => Some(Provider::Microsoft),
            Some(Preset::Google) if self.google_oauth => Some(Provider::Google),
            Some(Preset::Fastmail) if self.fast_oauth => Some(Provider::Fastmail),
            _ => None,
        };
        if self.kind == AccountKind::Imap && self.imap.trim().is_empty() {
            return blame("imap", "Enter the IMAP server.");
        }
        if !valid_mailbox(email) {
            return if apple_only {
                blame("apple", "Enter your Apple Account email address.")
            } else {
                blame("email", "Enter one email address, such as me@example.com.")
            };
        }
        if self.kind == AccountKind::Jmap && self.jmap_url.trim().is_empty() {
            return blame("jmap_url", "Enter the JMAP base URL.");
        }
        if self.kind == AccountKind::Jmap
            && self.smtp_submission
            && !token
            && self.smtp.trim().is_empty()
        {
            return blame("smtp", "Enter the SMTP server or choose JMAP submission.");
        }
        if oauth.is_none() && self.password.is_empty() {
            return blame(
                "password",
                match preset {
                    Some(Preset::Google) => "Enter your Google app password.",
                    Some(Preset::ICloud) => "Enter your Apple app-specific password.",
                    Some(_) => "Enter your Fastmail credential.",
                    None if token => "Enter your API token.",
                    None => "Enter your password.",
                },
            );
        }
        let mail = self.mail || google && !self.google_oauth;
        let tasks = self.tasks && (!google || self.google_oauth);
        let native = fast && self.fast_oauth || jmap;
        let mut spec = Spec {
            name: optional(&self.label).unwrap_or_else(|| email.into()),
            email: email.into(),
            enable_clamd: self.scan && mail,
            mail_disabled: !mail,
            tasks_enabled: Some(tasks),
            display_name: optional(&self.name).filter(|_| !apple_only),
            password: oauth.is_none().then_some(self.password),
            jmap_calendars: native && self.native_calendars,
            api_token: token,
            ..Default::default()
        };
        if preset.is_none() {
            spec.imap_host = self.imap.trim().into();
            spec.smtp_host = self.smtp.trim().into();
            spec.carddav_url = optional(&self.carddav);
            spec.caldav_url = optional(&self.caldav);
        }
        if jmap {
            spec.jmap_url = Some(if fast {
                "https://api.fastmail.com".into()
            } else {
                self.jmap_url.trim().into()
            });
            spec.imap_host.clear();
            if token || !self.smtp_submission {
                spec.smtp_host.clear();
            } else if fast {
                spec.smtp_host = "smtp.fastmail.com".into();
            }
        }
        if preset.is_some() && !fast && (!google || self.google_oauth) {
            spec.preset_services = Some(PresetServices {
                contacts: self.contacts,
                calendars: self.calendars,
            });
        }
        if preset == Some(Preset::Microsoft) {
            spec.graph_send = self.graph_send;
            spec.graph_receive = self.graph_receive;
        }
        if preset == Some(Preset::ICloud)
            && !apple_only
            && (self.contacts || self.calendars || tasks)
        {
            spec.dav_user = apple;
        }
        if spec.preset_services.is_none_or(|s| s.calendars)
            && (!(fast || jmap) || self.calendars && !spec.jmap_calendars && !(fast && token))
        {
            spec.calendar_mail_accounts = self.sources;
        }
        let [id, extra] = match oauth {
            Some(provider) => registration(provider)?,
            None => [None, None],
        };
        if preset == Some(Preset::Microsoft) {
            spec.microsoft_tenant = extra;
        } else {
            spec.client_secret = extra;
        }
        let result = match preset {
            Some(p) => spec.apply_preset(p, id).and_then(|()| {
                if fast {
                    spec.set_fastmail_services(
                        native && self.native_contacts,
                        self.contacts,
                        self.calendars,
                    )
                } else {
                    Ok(())
                }
            }),
            None if jmap => {
                if !self.contacts {
                    spec.carddav_url = None;
                }
                if !self.calendars {
                    spec.caldav_url = None;
                }
                spec.set_jmap_services(self.native_contacts, self.contacts, self.calendars)
            }
            None => Ok(()),
        };
        result.map_err(|e| (None, format!("{e:#}")))?;
        Ok(spec)
    }
}

#[test]
fn an_imap_account_ignores_hidden_provider_fields() {
    let input = AccountInput {
        email: " user@example.org ".into(),
        mail: true,
        imap: "imap.example.org".into(),
        password: " password ".into(),
        google_oauth: true,
        api_token: true,
        native_calendars: true,
        ..Default::default()
    };
    let spec = input.build(|_| unreachable!()).unwrap();
    assert_eq!(spec.email, "user@example.org");
    assert_eq!(spec.password.as_deref(), Some(" password "));
    assert!(!spec.api_token && !spec.jmap_calendars && spec.oauth.is_none());
}

#[test]
fn invalid_server_precedes_registration() {
    let input = AccountInput {
        kind: AccountKind::Jmap,
        email: "user@example.org".into(),
        ..Default::default()
    };
    assert_eq!(
        input.build(|_| unreachable!()).unwrap_err().0.as_deref(),
        Some("jmap_url")
    );
}
