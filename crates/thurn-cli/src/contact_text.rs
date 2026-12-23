use thurn_ical::vcard::Card;

/// A card as lines of "label: value".
pub(crate) fn describe(c: &Card, include_name_parts: bool) -> String {
    let mut out = format!("{}\n", thurn_base::terminal_text(&c.name(), false));
    let mut line = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            out += &format!("  {}: {}\n", thurn_base::terminal_text(k, false), thurn_base::terminal_text(&v.trim().replace('\n', " / "), false));
        }
    };
    let p = c.name_parts();
    if include_name_parts {
        line("name", p.join(" | ").trim_matches([' ', '|']));
    } else {
        let words = p.iter().map(|v| v.trim()).filter(|v| !v.is_empty()).collect::<Vec<_>>().join(" ");
        if words != c.name() { line("name", &words); }
    }
    line("nickname", &c.text("NICKNAME"));
    line("maiden name", &c.text("X-MAIDENNAME"));
    line("phonetic", &format!("{} {}", c.text("X-PHONETIC-FIRST-NAME"), c.text("X-PHONETIC-LAST-NAME")));
    let (co, dept) = c.company();
    line("company", &[co, dept].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", "));
    line("job title", &c.text("TITLE"));
    if c.is_company() {
        line("shown as", "company");
    }
    for (kind, what) in [("TEL", "phone"), ("EMAIL", "email"), ("URL", "web"), ("X-ABDATE", "date"), ("X-ABRELATEDNAMES", "related"), ("X-SOCIALPROFILE", "social")] {
        for f in c.fields(kind) {
            line(&format!("{what} ({})", f.label), &f.value);
        }
    }
    for a in c.postal() {
        let city = [a.city.as_str(), a.region.as_str(), a.code.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
        line(&format!("address ({})", a.label), &[a.street.clone(), city, a.country.clone()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", "));
    }
    for f in c.ims() {
        line(&format!("im ({})", f.label), &f.value);
    }
    line("birthday", &c.birthday());
    if let Some((b, m)) = c.photo() {
        line("photo", &format!("{m}, {} KB", b.len().div_ceil(1024)));
    }
    line("note", &c.text("NOTE"));
    out
}

#[test]
fn structured_names_and_details() {
    let card = thurn_ical::vcard::parse("BEGIN:VCARD\nVERSION:3.0\nFN:Ann Lee\nN:Lee;Ann;;;\nEMAIL;TYPE=WORK:a@work.test\nEMAIL;TYPE=HOME:a@home.test\nTEL;TYPE=WORK:555\nADR;TYPE=HOME:;;Main;Paris;;;France\nNOTE:Hello\nEND:VCARD\n").unwrap();
    let details = "  phone (work): 555\n  email (work): a@work.test\n  email (home): a@home.test\n  address (home): Main, Paris, France\n  note: Hello\n";
    assert_eq!(describe(&card, true), format!("Ann Lee\n  name: Ann |  | Lee\n{details}"));
    assert_eq!(describe(&card, false), format!("Ann Lee\n{details}"));
}
