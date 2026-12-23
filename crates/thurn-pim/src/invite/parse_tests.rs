use super::*;
use super::test_support::*;

#[test]
fn preview_closed_events_in_an_unterminated_calendar() {
    let exception = "BEGIN:VEVENT\r\nUID:inv1\r\nRECURRENCE-ID:20261217T220000Z\r\nSUMMARY:Changed occurrence\r\nEND:VEVENT\r\n";
    let unfinished = REQ.replace("END:VCALENDAR\r\n", exception);
    let mail = |parts: &[&str]| invitation_mail("preview", "alice@example.com", false, parts);
    let raw = mail(&[&unfinished]);
    let Some(InvitationPreview::Incomplete(inv)) = preview(&raw, "work") else { panic!("expected an incomplete invitation") };
    assert_eq!(inv.summary, "Board meeting");
    assert_eq!(inv.receiving_account, "work");
    assert_eq!(inv.ical.children_named("VEVENT").count(), 2);
    assert!(find(&raw, "work").is_none());

    let complete = REQ.replace("Board meeting", "Complete invitation");
    let Some(InvitationPreview::Complete(inv)) = preview(&mail(&[&unfinished, &complete]), "work") else {
        panic!("expected the complete invitation");
    };
    assert_eq!(inv.summary, "Complete invitation");
    assert!(preview(&mail(&[REQ.split("END:VALARM").next().unwrap()]), "work").is_none());
}

#[test]
fn reads_an_invitation() {
    let mail = format!("From: Alice <alice@example.com>\r\nTo: me@gmail.example\r\nSubject: Invitation\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nCome.\r\n--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n{REQ}--b--\r\n");
    let i = find(mail.as_bytes(), "work").unwrap();
    assert_eq!(i.method, "REQUEST");
    assert_eq!(i.summary, "Board meeting");
    assert_eq!(i.organizer.as_ref().unwrap().email, "alice@example.com");
    assert_eq!(i.attendees.len(), 2);
    assert_eq!(i.attendees[1].status(), "accepted");
    assert!(i.start.is_some());
}
