use super::*;

pub fn find(raw: &[u8], receiving_account: &str) -> Option<Invite> {
    match find_calendar_part(raw, receiving_account, false)? {
        InvitationPreview::Complete(inv) => Some(inv),
        InvitationPreview::Incomplete(_) => None,
    }
}

pub fn preview(raw: &[u8], receiving_account: &str) -> Option<InvitationPreview> {
    find_calendar_part(raw, receiving_account, true)
}

fn find_calendar_part(raw: &[u8], receiving_account: &str, allow_preview: bool) -> Option<InvitationPreview> {
    let mime = crate::attachments::PreviewMime::for_index(raw);
    let msg = mail_parser::MessageParser::default().parse(mime.raw())?;
    parsed_calendar_part(&msg, receiving_account, allow_preview)
}

pub fn parsed_calendar_part(msg: &mail_parser::Message, receiving_account: &str, allow_preview: bool) -> Option<InvitationPreview> {
    let identify = |mut inv: Invite| {
        inv.sender = crate::checks::message_sender(msg);
        inv.receiving_account = receiving_account.to_owned();
        inv
    };
    let mut incomplete = None;
    for (index, part) in msg.parts.iter().enumerate() {
        let is_cal = part.is_content_type("text", "calendar")
            || part.is_content_type("application", "ics")
            || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"));
        if !is_cal {
            continue;
        }
        let text = String::from_utf8_lossy(part.contents());
        if let Some(mut inv) = parse(&text) {
            if matches!(inv.method.as_str(), "REPLY" | "CANCEL") {
                inv.part = msg.message_id().map(|mid| InviteSource {
                    account: receiving_account.to_owned(), message_id: mid.into(),
                    part: index, sha256: crate::store::digest(part.contents()),
                });
            }
            return Some(InvitationPreview::Complete(identify(inv)));
        }
        if allow_preview && incomplete.is_none() {
            // Only supply the missing outer terminator. An open event or alarm
            // still leaves an unclosed component and cannot produce a preview.
            let text = text.trim_end_matches(['\r', '\n']);
            if text.lines().last().is_some_and(|line| line.eq_ignore_ascii_case("END:VEVENT"))
                && let Some(inv) = parse(&format!("{text}\r\nEND:VCALENDAR\r\n"))
                && inv.ical.name == "VCALENDAR"
            {
                incomplete = Some(InvitationPreview::Incomplete(identify(inv)));
            }
        }
    }
    incomplete
}

/// Reads an iCalendar text as an invitation (its first event).
pub fn parse(text: &str) -> Option<Invite> {
    let root = calendar::parse_ical(text)?;
    let ev = root.master_or_first()?;
    let obj = Object { graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root.clone() };
    // Show the first occurrence in the reader's local time.
    let occ = ev.get("DTSTART").and_then(calendar::when).and_then(|w| {
        let start = calendar::in_tz(w, Tz::LOCAL);
        let from = start.checked_sub(SignedDuration::from_hours(24)).unwrap_or(start);
        let to = from.checked_add(SignedDuration::from_hours(24 * 366 * 5)).unwrap_or(Tz::LOCAL.display(Timestamp::MAX));
        calendar::occurrences(std::slice::from_ref(&obj), from, to).into_iter().find(|o| o.uid == ev.text("UID"))
    });
    Some(Invite {
        part: None, checked: None,
        receiving_account: String::new(),
        sender: None,
        method: root.text("METHOD").to_ascii_uppercase(),
        uid: ev.text("UID"),
        sequence: ev.text("SEQUENCE").parse().unwrap_or(0),
        summary: Some(ev.text("SUMMARY")).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
        location: ev.text("LOCATION"),
        start: occ.as_ref().map(|o| o.start),
        end: occ.as_ref().map(|o| o.end),
        all_day: occ.as_ref().is_some_and(|o| o.all_day),
        recurring: ev.get("RRULE").is_some(),
        organizer: ev.get("ORGANIZER").map(Person::of),
        attendees: ev.all("ATTENDEE").map(Person::of).collect(),
        ical: root,
    })
}

pub(crate) fn when_text(inv: &Invite) -> String {
    match (inv.start, inv.end) {
        (Some(s), Some(e)) if inv.all_day => {
            let last = e.date().yesterday().unwrap_or(s.date());
            if last > s.date() { format!("{} – {}", s.strftime("%a %-d %b %Y"), last.strftime("%a %-d %b %Y")) } else { s.strftime("%a %-d %b %Y (all day)").to_string() }
        }
        (Some(s), Some(e)) => format!("{} {}–{} ({})", s.strftime("%a %-d %b %Y"), s.strftime("%H:%M"), e.strftime("%H:%M"), s.strftime("%Z")),
        _ => String::new(),
    }
}
