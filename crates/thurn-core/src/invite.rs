//! Handle iTIP messages over email using the original recipient identity for replies. Outgoing
//! meetings retain their chosen account and sender in X-THURN headers. Auto-apply updates existing
//! events without sending mail.

mod parse;
pub use parse::*;
mod identity;
pub use identity::*;
mod incoming;
pub use incoming::*;
mod outgoing;
pub use outgoing::*;
mod counter;
pub use counter::*;
mod freebusy;
pub use freebusy::*;
mod elsewhere;
pub use elsewhere::*;
mod auto;
pub use auto::*;
mod evidence;
use evidence::*;

use crate::Paths;
use crate::calendar::{self, Calendar, Object, Tz};
use crate::calendar_activity::{self as activity, Record};
use crate::compose::{Addr, Built};
use crate::config::Config;
use mail_parser::MimeHeaders;
use crate::store::{Store, InviteSource};
use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp};
use crate::calendar::CalendarTime;
use thurn_dav::ical::Component;
use thurn_dav::vcard::Prop;
use mail_builder::headers::address::Address as MbAddress;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::date::Date;
use mail_builder::mime::MimePart;

/// Private event properties identifying the sending account and address.
pub const X_ACCOUNT: &str = "X-THURN-ACCOUNT";
pub const X_FROM: &str = "X-THURN-FROM";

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

/// Busy time from a free/busy answer (UTC). `kind`: BUSY,
/// BUSY-TENTATIVE or BUSY-UNAVAILABLE.
#[derive(Clone, Debug, PartialEq)]
pub struct Busy {
    pub start: Timestamp,
    pub end: Timestamp,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct Invite {
    // Only complete calendar parts in stored mail can authorize a change.
    part: Option<InviteSource>,
    checked: Option<Result<(i64, Source), String>>,
    pub receiving_account: String,
    pub sender: Option<String>,
    /// REQUEST, REPLY, CANCEL, PUBLISH, …
    pub method: String,
    pub uid: String,
    pub sequence: i64,
    pub summary: String,
    pub location: String,
    pub start: Option<CalendarTime>,
    pub end: Option<CalendarTime>,
    pub all_day: bool,
    pub recurring: bool,
    pub organizer: Option<Person>,
    pub attendees: Vec<Person>,
    pub ical: Component,
}

/// The reader may display closed event records from an incomplete attachment.
#[derive(Clone)]
pub enum InvitationPreview {
    Complete(Invite),
    Incomplete(Invite),
}

use crate::calendar::utc_stamp;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod evidence_tests;
#[cfg(test)]
mod incoming_tests;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod auto_tests;
#[cfg(test)]
mod parse_tests;
#[cfg(test)]
mod outgoing_tests;
#[cfg(test)]
mod freebusy_tests;

#[cfg(test)]
mod elsewhere_tests {
    use super::*;

    /// Track responses independently when two identities hold copies of the same invitation.
    #[test]
    fn two_of_your_addresses() {
        let dir = std::env::temp_dir().join(format!("thurn-test-{}-elsewhere", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
        let acct = |n: &str, a: &str| format!("[[account]]\nname = \"{n}\"\n[[account.identity]]\naddress = \"{a}\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"p\"\n[account.cal]\nurl = \"https://x/\"\n");
        std::fs::write(&paths.config_file, acct("home", "alex@home.example") + &acct("work", "alex@work.example")).unwrap();
        let cfg = Config::load(&paths.config_file).unwrap();
        let when = (Timestamp::now() + SignedDuration::from_hours(24 * 7)).strftime("%Y%m%dT150000Z").to_string();
        let ev = |first: &str, second: &str| {
            format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:dup1\r\nSUMMARY:Call\r\nDTSTART:{when}\r\nDURATION:PT1H\r\nORGANIZER:mailto:boss@x.example\r\n{first}\r\n{second}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
        };
        let accepted_home = "ATTENDEE;PARTSTAT=ACCEPTED:mailto:alex@home.example";
        let open_work = "ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:alex@work.example";
        {
            let s = Store::open(&paths).unwrap();
            let c1 = s.upsert_calendar("home", "https://x/home/", "home", "", false, false).unwrap();
            let c2 = s.upsert_calendar("work", "https://x/work/", "work", "", false, false).unwrap();
            s.put_event(c1, "https://x/home/1.ics", "e1", &ev(accepted_home, open_work)).unwrap();
            s.put_event(c2, "https://x/work/1.ics", "e2", &ev(open_work, accepted_home)).unwrap();
        }
        // The first pass establishes a baseline for later external changes.
        assert!(answered_elsewhere(&cfg, &paths).unwrap().is_empty());
        assert!(answered_elsewhere(&cfg, &paths).unwrap().is_empty(), "two copies for two addresses are not a change");
        // Simulate a response recorded on another device.
        {
            let s = Store::open(&paths).unwrap();
            let c2 = s.upsert_calendar("work", "https://x/work/", "work", "", false, false).unwrap();
            s.put_event(c2, "https://x/work/1.ics", "e3", &ev(&open_work.replace("NEEDS-ACTION", "ACCEPTED"), accepted_home)).unwrap();
        }
        let found = answered_elsewhere(&cfg, &paths).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].email.as_str(), found[0].partstat.as_str()), ("alex@work.example", "ACCEPTED"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn attendee_quotes_display_names() {
    let addr = Addr { name: Some("Doe, \"Alex\"".into()), email: "a@example.org".into() };
    let prop = person_prop("ATTENDEE", &addr);
    assert_eq!(prop.params, [("CN".into(), "\"Doe, Alex\"".into())]);
}
