use super::*;
use thurn_ical::ical;
use super::test_support::*;

#[test]
fn answers_and_people() {
    let mut root = ical::parse(REQ).unwrap();
    set_partstat(&mut root, "ME@gmail.example", "ACCEPTED");
    let ev = root.children_named("VEVENT").next().unwrap();
    let me = ev.all("ATTENDEE").find(|p| p.value.contains("me@")).unwrap();
    assert_eq!(Component::param(me, "PARTSTAT"), Some("ACCEPTED"));
    assert_eq!(Component::param(me, "RSVP"), None);
    // Strip private alarms and application metadata before sending.
    let mut ev2 = ev.clone();
    ev2.set_raw(X_ACCOUNT, &[], "gmail");
    let out = itip_event(&ev2);
    assert!(out.children.is_empty() && out.get(X_ACCOUNT).is_none());
    // Preserve attendee responses when the organizer edits the meeting.
    let mut e = ev.clone();
    let from = Addr { name: Some("Alex".into()), email: "alex@primary.example".into() };
    set_people(&mut e, "primary", &from, &[Addr { name: None, email: "bob@example.com".into() }, Addr { name: Some("Carol".into()), email: "carol@example.com".into() }]);
    let (org, att) = people(&e);
    assert_eq!(org.unwrap().email, "alex@primary.example");
    assert_eq!(att.iter().map(|p| (p.email.as_str(), p.status())).collect::<Vec<_>>(), vec![
        ("alex@primary.example", "accepted"),
        ("bob@example.com", "accepted"),
        ("carol@example.com", "no answer yet")
    ]);
    assert_eq!(e.text(X_ACCOUNT), "primary");
}

#[test]
fn imip_message() {
    let mut reply = ical::parse(REQ).unwrap();
    reply.set_raw("METHOD", &[], "REPLY");
    let make = |cfg: &Config| build(cfg, "primary", &Addr { name: Some("Me".into()), email: "me@gmail.example".into() },
        &[Addr { name: None, email: "alice@example.com".into() }], "Accepted: Board meeting", "ok", &reply).unwrap();
    let b = make(&toml::from_str("").unwrap());
    assert!(String::from_utf8_lossy(&b.message).contains("\r\nUser-Agent: Thurn\r\n"));
    let private = make(&toml::from_str("[compose]\nuser_agent = false").unwrap());
    assert!(!String::from_utf8_lossy(&private.message).contains("User-Agent:"));
    let m = mail_parser::MessageParser::default().parse(&b.message).unwrap();
    assert_eq!(m.from().unwrap().first().unwrap().address().unwrap(), "me@gmail.example");
    let raw = String::from_utf8_lossy(&b.message).to_string();
    assert!(raw.contains("text/calendar") && raw.contains("method=\"REPLY\"") || raw.contains("method=REPLY"), "{raw}");
    assert_eq!(b.recipients, vec!["alice@example.com"]);
    assert!(raw.contains("text/html") && raw.contains("text/plain"), "{raw}");
}
#[test]
fn html_part() {
    let h = html_of("Me has accepted this invitation:\n\nBoard <meeting>\nWed 10 Dec\n\nsee you");
    assert!(h.contains("<b style=\"font-size:120%\">Board &lt;meeting&gt;</b><br>Wed 10 Dec"), "{h}");
}
