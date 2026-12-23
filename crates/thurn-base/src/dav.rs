//! Addresses and kinds of DAV services.
use crate::origins::require_https;
use anyhow::{Context, Result};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Contacts,
    Calendars,
}

impl Kind {
    pub fn well_known(self) -> &'static str {
        match self {
            Kind::Contacts => "/.well-known/carddav",
            Kind::Calendars => "/.well-known/caldav",
        }
    }
    pub fn home_set(self) -> &'static str {
        match self {
            Kind::Contacts => "addressbook-home-set",
            Kind::Calendars => "calendar-home-set",
        }
    }
    pub fn ns(self) -> &'static str {
        match self {
            Kind::Contacts => "urn:ietf:params:xml:ns:carddav",
            Kind::Calendars => "urn:ietf:params:xml:ns:caldav",
        }
    }
    pub fn collection_type(self) -> &'static str {
        match self {
            Kind::Contacts => "addressbook",
            Kind::Calendars => "calendar",
        }
    }
    pub fn data(self) -> &'static str {
        match self {
            Kind::Contacts => "address-data",
            Kind::Calendars => "calendar-data",
        }
    }
    pub fn content_type(self) -> &'static str {
        match self {
            Kind::Contacts => "text/vcard; charset=utf-8",
            Kind::Calendars => "text/calendar; charset=utf-8",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Contacts => "vcf",
            Kind::Calendars => "ics",
        }
    }
}

/// Where to start looking, for providers whose root doesn't lead there.
pub fn preset(host_or_email: &str, kind: Kind) -> Option<String> {
    let domain = host_or_email.rsplit('@').next()?.to_ascii_lowercase();
    let fastmail = ["fastmail.com", "fastmail.fm", "messagingengine.com"];
    let google = ["gmail.com", "googlemail.com", "google.com"];
    if fastmail.iter().any(|d| domain == *d || domain.ends_with(&format!(".{d}"))) {
        return Some(match kind {
            Kind::Contacts => "https://carddav.fastmail.com/".into(),
            Kind::Calendars => "https://caldav.fastmail.com/".into(),
        });
    }
    if matches!(domain.as_str(), "icloud.com" | "me.com" | "mac.com" | "imap.mail.me.com") {
        return Some(match kind {
            Kind::Contacts => "https://contacts.icloud.com/".into(),
            Kind::Calendars => "https://caldav.icloud.com/".into(),
        });
    }
    if google.contains(&domain.as_str()) {
        return Some(google_url(host_or_email, kind));
    }
    None
}

pub fn google_url(user: &str, kind: Kind) -> String {
    let who = if user.contains('@') { user } else { "me" };
    match kind {
        Kind::Contacts => format!("https://www.googleapis.com/carddav/v1/principals/{who}/"),
        Kind::Calendars => format!("https://apidata.googleusercontent.com/caldav/v2/{who}/user"),
    }
}

/// Parse a configured DAV endpoint. A bare host uses HTTPS.
pub fn server_url(base: &str) -> Result<Url> {
    let base = base.trim();
    let full = if base.contains("://") { base.to_string() } else { format!("https://{base}") };
    let mut base = Url::parse(&full).with_context(|| format!("bad server address {base}"))?;
    if !base.path().ends_with('/') && !base.path().contains('.') {
        let p = format!("{}/", base.path());
        base.set_path(&p);
    }
    require_https(&base)?;
    Ok(base)
}
