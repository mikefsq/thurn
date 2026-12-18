//! Track incoming invitations, updates, cancellations, and responses recorded on other
//! devices. Record outgoing messages, delivery failures, applied changes, and
//! dismissals. Sending a calendar reply requires user action.

use crate::Paths;
use crate::calendar::{self, Object};
use crate::config::Config;
use crate::invite::{self, Elsewhere, Invite, Person};
use crate::store::Store;
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};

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
    /// "Answer: Accepted", "Invitation", "Cancellation", …
    pub fn what(&self) -> String {
        method_name(&self.method, &self.detail)
    }
}

/// A logging failure must not interrupt the calendar action.
pub fn record(paths: &Paths, r: Record) {
    if let Err(e) = Store::open(paths).and_then(|s| s.add_calendar_log(&r)) {
        log::warn!("calendar log: {e:#}");
    }
}

pub fn history(paths: &Paths, limit: usize) -> Result<Vec<Record>> {
    Store::open(paths)?.calendar_log(limit)
}

pub fn method_name(method: &str, _detail: &str) -> String {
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
    .to_string()
}

/// Incoming calendar mail awaiting review.
#[derive(Clone, Debug)]
pub struct Incoming {
    /// Filename relative to the invitation queue.
    pub file: String,
    pub inv: Invite,
    /// Proposed calendar changes, one per line.
    pub changes: Vec<String>,
    /// Original message row, account and folder.
    pub message: Option<(i64, String, String)>,
    /// Include sender warnings from the original message checks.
    pub warnings: Vec<String>,
    pub at: i64,
}

/// Include pending external responses and upcoming calendar mail outside Junk and Trash.
pub fn pending(cfg: &Config, paths: &Paths) -> Result<(Vec<Elsewhere>, Vec<Incoming>)> {
    let elsewhere = invite::answered_elsewhere(cfg, paths)?;
    let store = Store::open(paths)?;
    let answered = store.answered()?;
    let log = store.calendar_log(5000)?;
    // Keep items that automatic processing skipped available for manual review.
    let done = store.calendar_log_files()?;
    let me = |email: &str| cfg.accounts.iter().any(|a| a.is_me(email));
    let now = Timestamp::now();
    let mut files: Vec<(i64, String, std::path::PathBuf)> = std::fs::read_dir(paths.invites())
        .map(|d| {
            d.flatten()
                .filter_map(|f| {
                    let t = f.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
                    Some((t, f.file_name().to_string_lossy().to_string(), f.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<Incoming> = vec![];
    for (at, name, path) in files {
        if done.contains(&name) {
            continue;
        }
        let Some(mut inv) = std::fs::read(&path).ok().and_then(|b| invite::parse(&String::from_utf8_lossy(&b))) else { continue };
        // Recurring invitations use arrival time because the first occurrence may be in the past.
        let current = match inv.end.or(inv.start) {
            _ if inv.recurring => at > (now - SignedDuration::from_hours(24 * 60)).as_second(),
            Some(end) => end.instant > now - SignedDuration::from_hours(24),
            None => false,
        };
        if !current {
            continue;
        }
        let organizer = inv.organizer.as_ref().map(|p| p.email.clone()).unwrap_or_default();
        let msg = store.invite_mail(&name)?;
        inv.receiving_account = store.invite_source(&name)?.map(|src| src.account).or_else(|| msg.as_ref().map(|m| m.1.clone())).unwrap_or_default();
        if let Some(m) = &msg && let Some(raw) = store.load_body(m.0)? && let Some(mail) = mail_parser::MessageParser::default().parse(&raw[..]) {
            inv.sender = crate::checks::message_sender(&mail);
        }
        let matches = invite::existing(cfg, &store, &inv.receiving_account, &inv.uid)?;
        let stored = match matches.as_slice() { [(o, _)] => Some(o), _ => None };
        let handled_later = |methods: &[&str]| log.iter().any(|r| r.account == inv.receiving_account && r.uid == inv.uid && r.at >= at && methods.contains(&r.method.as_str()));
        let waits = |stored: Option<&Object>| match inv.method.as_str() {
            // Sent copies of outgoing meeting mail require no recipient action.
            "REQUEST" | "CANCEL" | "ADD" if me(&organizer) => false,
            "REQUEST" | "ADD" => match stored {
                Some(o) => {
                    let mine = invite::my_status(&o.ical, cfg);
                    invite::current_revision(&inv, o, true).unwrap_or(false) || mine.as_deref() == Some("NEEDS-ACTION")
                }
                None => !answered.keys().any(|(u, i, addr)| *u == inv.uid && *i == 0 && cfg.account(&inv.receiving_account).is_ok_and(|a| a.is_me(addr))) && !handled_later(&["REPLY"]),
            },
            "CANCEL" => stored.is_some_and(|o| still_has(o, &inv)),
            "REPLY" => stored.is_some_and(|o| me(&invite::organizer_of(o)) && reply_differs(o, &inv)) && !inv.attendees.iter().all(|p| me(&p.email)),
            // Only the organizer can act on a proposed time.
            "COUNTER" => stored.is_some_and(|o| me(&invite::organizer_of(o))) && !inv.attendees.iter().all(|p| me(&p.email)) && !handled_later(&["REQUEST", "DECLINECOUNTER"]),
            _ => false,
        };
        // Prompt for a calendar only if at least one copy needs action.
        let waiting = if matches.len() > 1 { matches.iter().any(|(o, _)| waits(Some(o))) } else { waits(stored) };
        if !waiting {
            continue;
        }
        // Keep the latest item per event and action type.
        if out.iter().any(|x| x.inv.receiving_account == inv.receiving_account && x.inv.uid == inv.uid && x.inv.method == inv.method && x.inv.sender == inv.sender && x.inv.ical == inv.ical) {
            continue;
        }
        if msg.as_ref().is_some_and(|m| matches!(m.3.as_deref(), Some("junk") | Some("trash"))) {
            continue;
        }
        let mut warnings: Vec<String> = msg
            .as_ref()
            .and_then(|m| store.load_checks(m.0).ok().flatten())
            .map(|r| r.findings.iter().filter(|f| f.level >= 1).map(|f| f.text.clone()).collect())
            .unwrap_or_default();
        // Only the recorded organizer may update an existing event.
        if let Some(o) = stored
            && matches!(inv.method.as_str(), "REQUEST" | "ADD" | "CANCEL")
        {
            let real = invite::organizer_of(o);
            if !real.is_empty() && !real.eq_ignore_ascii_case(&organizer) {
                warnings.insert(0, format!("Not from this event's organizer ({real}): it says it's from {}", blank(&organizer)));
            }
        }
        out.push(Incoming {
            changes: changes(stored, &inv, cfg),
            message: msg.as_ref().map(|m| (m.0, m.1.clone(), m.2.clone())),
            at: msg.as_ref().map(|m| m.4).unwrap_or(at),
            file: name,
            inv,
            warnings,
        });
    }
    Ok((elsewhere, out))
}

/// Recording the dismissal keeps this item out of the queue on later scans.
pub fn dismiss(paths: &Paths, i: &Incoming) -> Result<()> {
    Store::open(paths)?.dismiss_invitation(&i.file)?;
    let mut r = Record::new("in", "dismissed", &i.inv.method);
    r.uid = i.inv.uid.clone();
    r.summary = i.inv.summary.clone();
    r.people = from_of(&i.inv);
    r.detail = i.changes.join("\n");
    r.file = i.file.clone();
    r.account = i.message.as_ref().map(|m| m.1.clone()).unwrap_or_default();
    record(paths, r);
    Ok(())
}

/// Use the responding attendee for replies and proposals, otherwise the organizer.
pub fn from_of(inv: &Invite) -> String {
    let show = |p: &Person| p.name.as_ref().map(|n| format!("{n} <{}>", p.email)).unwrap_or(p.email.clone());
    match inv.method.as_str() {
        "REPLY" => inv.sender.as_deref().and_then(|sender| inv.attendees.iter().find(|p| p.email.eq_ignore_ascii_case(sender)))
            .map(show).or_else(|| inv.sender.clone()).unwrap_or_default(),
        "COUNTER" | "REFRESH" => inv.attendees.iter().map(show).collect::<Vec<_>>().join(", "),
        _ => inv.organizer.as_ref().map(show).unwrap_or_default(),
    }
}

/// True while the cancelled event or any targeted instance still exists locally.
fn still_has(o: &Object, inv: &Invite) -> bool {
    let times: Vec<i64> = inv.ical.children_named("VEVENT").filter_map(|e| e.get("RECURRENCE-ID").and_then(calendar::when).map(calendar::key)).collect();
    if times.is_empty() {
        return !o.ical.children_named("VEVENT").all(|e| e.text("STATUS").eq_ignore_ascii_case("CANCELLED"));
    }
    let gone: Vec<i64> = o.ical.children_named("VEVENT").flat_map(|e| e.all("EXDATE").filter_map(calendar::when).map(calendar::key).collect::<Vec<_>>()).collect();
    times.iter().any(|k| !gone.contains(k))
}

/// An attendee response that differs from the local event.
fn reply_differs(o: &Object, inv: &Invite) -> bool {
    inv.sender.as_ref().is_some_and(|sender| invite::reply_update(o, inv, sender).is_ok_and(|(updated, _)| updated != o.ical))
}

/// Describe the effect of applying the incoming calendar message.
pub fn changes(stored: Option<&Object>, inv: &Invite, cfg: &Config) -> Vec<String> {
    let who = from_of(inv);
    let mut out = vec![];
    let when = invite::when_text(inv);
    match inv.method.as_str() {
        "REQUEST" | "ADD" => match stored.and_then(|o| invite::parse(&o.ical.to_string())) {
            None => {
                out.push(format!("New invitation from {who}"));
                if !when.is_empty() {
                    out.push(format!("When: {when}{}", if inv.recurring { " (repeats)" } else { "" }));
                }
                if !inv.location.is_empty() {
                    out.push(format!("Where: {}", inv.location));
                }
            }
            Some(old) => {
                let old_when = invite::when_text(&old);
                if old_when != when {
                    out.push(format!("Time: {old_when} → {when}"));
                }
                if old.location != inv.location {
                    out.push(format!("Place: {} → {}", blank(&old.location), blank(&inv.location)));
                }
                if old.summary != inv.summary {
                    out.push(format!("Title: {} → {}", old.summary, inv.summary));
                }
                if old.recurring != inv.recurring {
                    out.push(if inv.recurring { "Now repeats".into() } else { "No longer repeats".into() });
                }
                let names = |v: &[Person]| v.iter().map(|p| p.email.to_lowercase()).collect::<Vec<_>>();
                let (was, now) = (names(&old.attendees), names(&inv.attendees));
                let added: Vec<&String> = now.iter().filter(|e| !was.contains(e)).collect();
                let removed: Vec<&String> = was.iter().filter(|e| !now.contains(e)).collect();
                if !added.is_empty() {
                    out.push(format!("Invited: {}", added.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
                }
                if !removed.is_empty() {
                    out.push(format!("No longer invited: {}", removed.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
                }
                if inv.attendees.iter().any(|p| cfg.accounts.iter().any(|a| a.is_me(&p.email)) && p.partstat == "NEEDS-ACTION") {
                    out.push("Asks for your answer".into());
                }
                if out.is_empty() {
                    out.push(format!("Updated by {who}"));
                } else {
                    out.insert(0, format!("Changed by {who}"));
                }
            }
        },
        "CANCEL" => {
            let times = inv.ical.children_named("VEVENT").filter(|e| e.get("RECURRENCE-ID").is_some()).count();
            out.push(if times > 0 { format!("{who} canceled {} of the times", times) } else { format!("{who} canceled the event") });
            if !when.is_empty() {
                out.push(format!("When: {when}"));
            }
        }
        "REPLY" => {
            for p in inv.attendees.iter().filter(|p| inv.sender.as_ref().is_some_and(|s| p.email.eq_ignore_ascii_case(s))) {
                out.push(format!("{} {}", p.name.clone().unwrap_or(p.email.clone()), p.status()));
            }
        }
        "COUNTER" => {
            out.push(format!("{who} proposes a new time"));
            if !when.is_empty() {
                out.push(format!("Proposed: {when}"));
            }
            if let Some(old) = stored.and_then(|o| invite::parse(&o.ical.to_string())) {
                out.push(format!("Now: {}", invite::when_text(&old)));
            }
        }
        _ => {}
    }
    let comment = inv.ical.children_named("VEVENT").next().map(|e| e.text("COMMENT")).unwrap_or_default();
    if !comment.trim().is_empty() {
        out.push(format!("Comment: “{}”", comment.trim()));
    }
    out
}

fn blank(s: &str) -> &str {
    if s.trim().is_empty() { "(none)" } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u1\r\nSEQUENCE:0\r\nSUMMARY:Board\r\nLOCATION:Room 1\r\nDTSTART:20991210T100000Z\r\nDTEND:20991210T110000Z\r\nORGANIZER;CN=Alice:mailto:alice@example.com\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:me@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn says_what_changed() {
        let cfg: Config = toml::from_str("").unwrap();
        let stored = Object { graph: Default::default(), id: 1, calendar: 1, url: String::new(), etag: String::new(), ical: calendar::parse_ical(OLD).unwrap() };
        let new = OLD.replace("SEQUENCE:0", "SEQUENCE:1").replace("T100000Z", "T120000Z").replace("T110000Z", "T130000Z").replace("Room 1", "Room 2").replace("VERSION:2.0", "METHOD:REQUEST\r\nVERSION:2.0");
        let inv = invite::parse(&new).unwrap();
        let c = changes(Some(&stored), &inv, &cfg);
        assert!(c[0].starts_with("Changed by Alice"), "{c:?}");
        assert!(c.iter().any(|l| l.starts_with("Time: ") && l.contains("→")), "{c:?}");
        assert!(c.iter().any(|l| l == "Place: Room 1 → Room 2"), "{c:?}");
        let c = changes(None, &inv, &cfg);
        assert!(c[0].starts_with("New invitation from Alice"), "{c:?}");
        let cancel = invite::parse(&OLD.replace("VERSION:2.0", "METHOD:CANCEL\r\nVERSION:2.0")).unwrap();
        assert!(changes(Some(&stored), &cancel, &cfg)[0].contains("canceled the event"));
        assert!(still_has(&stored, &cancel));
    }

    #[test]
    fn an_event_in_two_calendars_lists_only_what_would_wait() -> Result<()> {
        let cfg: Config = toml::from_str("[[account]]\nname = 'a'\n[[account.identity]]\naddress = 'me@example.com'\n[account.imap]\nhost = 'h'\nuser = 'u'\n[account.auth]\nmethod = 'password'\npassword = 'p'\n[account.cal]\n")?;
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let mut store = Store::open(&paths)?;
        // Both calendars contain the same meeting with Bob already accepted.
        let mine = OLD.replace("alice@example.com", "me@example.com").replace("PARTSTAT=ACCEPTED:mailto:me@example.com", "PARTSTAT=ACCEPTED:mailto:bob@example.com");
        for url in ["/one", "/two"] {
            let c = store.upsert_calendar("a", url, "Calendar", "", false, false)?;
            store.put_event(c, "event", "1", &mine)?;
        }
        let reply = |partstat: &str| mine.replace("VERSION:2.0", "METHOD:REPLY\r\nVERSION:2.0").replace("PARTSTAT=ACCEPTED", &format!("PARTSTAT={partstat}"));
        let mut receive = |folder: &str, role: &str, uid: u32, from: &str, part: &str| -> Result<()> {
            let raw = format!("From: {from}\r\nTo: me@example.com\r\nSubject: Board\r\nMessage-ID: <{uid}@x>\r\nMIME-Version: 1.0\r\nContent-Type: text/calendar; charset=utf-8\r\n\r\n{part}");
            let f = store.upsert_folder("a", folder, Some("/"), Some(role), true)?;
            store.insert_headers(f, &[crate::store::parse_header(uid, raw.as_bytes(), Some(1), raw.len() as u32, 0)])?;
            store.store_body(f, uid, raw.as_bytes())?;
            Ok(())
        };
        // Only the newly received answer should require action.
        receive("Sent", "sent", 1, "me@example.com", &mine.replace("VERSION:2.0", "METHOD:REQUEST\r\nVERSION:2.0"))?;
        receive("INBOX", "inbox", 2, "bob@example.com", &reply("ACCEPTED"))?;
        receive("INBOX", "inbox", 3, "bob@example.com", &reply("DECLINED"))?;
        drop(store);
        let (_, waiting) = pending(&cfg, &paths)?;
        assert_eq!(waiting.len(), 1, "{:?}", waiting.iter().map(|i| (&i.inv.method, &i.message)).collect::<Vec<_>>());
        assert_eq!(waiting[0].inv.method, "REPLY");
        assert!(waiting[0].inv.ical.to_string().contains("DECLINED"));
        Ok(())
    }
}
