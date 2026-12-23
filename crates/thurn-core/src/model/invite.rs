//! People and activity records of calendar mail.
use super::mail::Addr;
use jiff::Timestamp;
use thurn_ical::{ical::Component, vcard::Prop};

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub email: String,
    pub name: Option<String>,
    /// NEEDS-ACTION, ACCEPTED, TENTATIVE, DECLINED, DELEGATED
    pub partstat: String,
}

impl Person {
    pub(crate) fn of(p: &Prop) -> Person {
        let value = p.value.trim();
        let email = value.split_once(':').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto")).map_or(value, |(_, address)| address);
        Person {
            email: email.to_owned(),
            // Outlook can repeat the address in the display-name field.
            name: Component::param(p, "CN").filter(|n| !n.contains('@')).map(str::to_string),
            partstat: Component::param(p, "PARTSTAT").unwrap_or("NEEDS-ACTION").to_ascii_uppercase(),
        }
    }
    pub fn addr(&self) -> Addr {
        Addr { name: self.name.clone(), email: self.email.clone() }
    }
    /// Display labels for attendee response states.
    pub fn status(&self) -> &'static str {
        match self.partstat.as_str() {
            "ACCEPTED" => "accepted",
            "TENTATIVE" => "maybe",
            "DECLINED" => "declined",
            "DELEGATED" => "delegated",
            _ => "no answer yet",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub at: i64,
    /// Incoming records describe received mail. Outgoing records include send decisions.
    pub direction: String,
    /// Delivery or processing outcome shown in Calendar Activity.
    pub outcome: String,
    /// REPLY, REQUEST, CANCEL, COUNTER, DECLINECOUNTER, …
    pub method: String,
    pub account: String,
    pub uid: String,
    pub instance: i64,
    pub summary: String,
    /// Recipient for outgoing mail or sender for incoming mail.
    pub people: String,
    /// One display line per change.
    pub detail: String,
    pub message_id: String,
    /// Queue filename for incoming activity.
    pub file: String,
}

impl Record {
    pub fn new(direction: &str, outcome: &str, method: &str) -> Self {
        Record { at: Timestamp::now().as_second(), direction: direction.into(), outcome: outcome.into(), method: method.into(), ..Default::default() }
    }
    /// Activity label, independent of the outcome and details.
    pub fn what(&self) -> &str {
        method_name(&self.method)
    }
}

pub fn method_name(method: &str) -> &str {
    match method {
        "REQUEST" => "Invitation",
        "REPLY" => "Answer",
        "CANCEL" => "Cancellation",
        "COUNTER" => "New time proposed",
        "DECLINECOUNTER" => "Proposal declined",
        "ADD" => "Added times",
        "REFRESH" => "Asked for the latest",
        "PUBLISH" => "Published event",
        other => other,
    }
}
