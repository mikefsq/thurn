//! A card's fields as Apple Contacts and Fastmail show them: the parts of
//! the name, company, labeled phones, emails, addresses, web pages, dates,
//! related names, instant messaging and social profiles, birthday, photo.
//!
//! Use Apple vCard 3 TYPE values for standard labels and grouped X-ABLabel properties for custom
//! labels. Preserve untouched property lines verbatim.

use crate::vcard::{Card, Prop, components, escape};
use base64::Engine;

/// A contact label may be a standard type, service name or user-defined string.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Field {
    pub label: String,
    pub value: String,
}

impl Field {
    pub fn new(label: &str, value: &str) -> Field {
        Field { label: label.into(), value: value.into() }
    }
}

/// A postal address (ADR).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Address {
    pub label: String,
    /// May hold several lines.
    pub street: String,
    pub city: String,
    pub region: String,
    pub code: String,
    pub country: String,
    pub pobox: String,
    pub ext: String,
}

impl Address {
    pub fn is_empty(&self) -> bool {
        [&self.street, &self.city, &self.region, &self.code, &self.country, &self.pobox, &self.ext].iter().all(|s| s.trim().is_empty())
    }
    fn value(&self) -> String {
        [&self.pobox, &self.ext, &self.street, &self.city, &self.region, &self.code, &self.country].iter().map(|s| escape(s.trim())).collect::<Vec<_>>().join(";")
    }
}

/// The labels offered for each kind of field (the first is the default).
pub fn labels(kind: &str) -> &'static [&'static str] {
    match kind {
        "TEL" => &["mobile", "iPhone", "home", "work", "main", "home fax", "work fax", "other fax", "pager", "other"],
        "EMAIL" | "ADR" => &["home", "work", "other"],
        "URL" => &["homepage", "home", "work", "other"],
        "X-ABDATE" => &["anniversary", "other"],
        "X-ABRELATEDNAMES" => &["spouse", "partner", "child", "mother", "father", "parent", "brother", "sister", "friend", "assistant", "manager", "other"],
        "IMPP" => &["Skype", "Jabber", "Google Talk", "Facebook", "AIM", "ICQ", "MSN", "Yahoo", "QQ", "Gadu-Gadu"],
        "X-SOCIALPROFILE" => &["twitter", "facebook", "linkedin", "flickr", "myspace", "sinaweibo", "mastodon", "github"],
        _ => &["other"],
    }
}

/// Apple's own label words (`_$!<Word>!$_`) by our label.
const APPLE: &[(&str, &str)] = &[
    ("other", "Other"),
    ("homepage", "HomePage"),
    ("anniversary", "Anniversary"),
    ("spouse", "Spouse"),
    ("partner", "Partner"),
    ("child", "Child"),
    ("mother", "Mother"),
    ("father", "Father"),
    ("parent", "Parent"),
    ("brother", "Brother"),
    ("sister", "Sister"),
    ("friend", "Friend"),
    ("assistant", "Assistant"),
    ("manager", "Manager"),
    ("mobile", "Mobile"),
    ("home", "Home"),
    ("work", "Work"),
    ("main", "Main"),
    ("pager", "Pager"),
];

fn apple_label(s: &str) -> String {
    match s.strip_prefix("_$!<").and_then(|x| x.strip_suffix(">!$_")) {
        Some(w) => APPLE.iter().find(|(_, a)| a.eq_ignore_ascii_case(w)).map(|(l, _)| l.to_string()).unwrap_or_else(|| w.to_lowercase()),
        None => s.to_string(),
    }
}

fn type_label(name: &str, types: &[String]) -> String {
    let has = |t: &str| types.iter().any(|x| x == t);
    match name {
        "TEL" if has("fax") => (if has("home") { "home fax" } else if has("work") { "work fax" } else { "other fax" }).into(),
        "TEL" if has("iphone") => "iPhone".into(),
        "TEL" if has("cell") || has("mobile") => "mobile".into(),
        "TEL" if has("main") => "main".into(),
        "TEL" if has("pager") => "pager".into(),
        "X-SOCIALPROFILE" => types.iter().find(|t| *t != "pref").cloned().unwrap_or_else(|| "other".into()),
        "ANNIVERSARY" => "anniversary".into(),
        "RELATED" => types.iter().find(|t| *t != "pref").cloned().unwrap_or_else(|| "other".into()),
        _ if has("home") => "home".into(),
        _ if has("work") => "work".into(),
        _ => "other".into(),
    }
}

/// TYPE values and (if TYPE can't say it) an X-ABLabel text for a label.
fn label_params(name: &str, label: &str) -> (Vec<&'static str>, Option<String>) {
    let l = label.trim().to_lowercase();
    let apple = |w: &str| Some(format!("_$!<{w}>!$_"));
    let std = APPLE.iter().find(|(k, _)| *k == l).map(|(_, a)| *a);
    match (name, l.as_str()) {
        ("TEL", "mobile") => (vec!["CELL", "VOICE"], None),
        ("TEL", "iphone") => (vec!["IPHONE", "CELL", "VOICE"], None),
        ("TEL", "home") => (vec!["HOME", "VOICE"], None),
        ("TEL", "work") => (vec!["WORK", "VOICE"], None),
        ("TEL", "main") => (vec!["MAIN"], None),
        ("TEL", "home fax") => (vec!["HOME", "FAX"], None),
        ("TEL", "work fax") => (vec!["WORK", "FAX"], None),
        ("TEL", "other fax") => (vec!["OTHER", "FAX"], None),
        ("TEL", "pager") => (vec!["PAGER"], None),
        ("EMAIL", "home") => (vec!["INTERNET", "HOME"], None),
        ("EMAIL", "work") => (vec!["INTERNET", "WORK"], None),
        ("EMAIL", _) => (vec!["INTERNET"], std.and_then(apple).or(Some(label.trim().to_string()))),
        ("ADR" | "URL", "home") => (vec!["HOME"], None),
        ("ADR" | "URL", "work") => (vec!["WORK"], None),
        ("X-SOCIALPROFILE", _) => (vec![], None),
        (_, "") => (vec![], apple("Other")),
        _ => (vec![], std.map(|w| format!("_$!<{w}>!$_")).or(Some(label.trim().to_string()))),
    }
}

impl Card {
    pub fn label_of(&self, p: &Prop) -> String {
        if !p.group.is_empty()
            && let Some(l) = self.props.iter().find(|q| q.name == "X-ABLABEL" && q.group.eq_ignore_ascii_case(&p.group))
        {
            return apple_label(&l.text());
        }
        type_label(&p.name, &p.types())
    }

    /// prefix, given, middle, family, suffix
    pub fn name_parts(&self) -> [String; 5] {
        let c = self.get("N").map(|n| components(&n.value)).unwrap_or_default();
        let g = |i: usize| c.get(i).cloned().unwrap_or_default();
        [g(3), g(1), g(2), g(0), g(4)]
    }

    /// Sets N (and FN from it, or the company for a company card).
    pub fn set_name_parts(&mut self, parts: &[String; 5]) {
        let [prefix, given, middle, family, suffix] = parts;
        let v = [family, given, middle, prefix, suffix].iter().map(|s| escape(s.trim())).collect::<Vec<_>>().join(";");
        match self.props.iter_mut().find(|p| p.name == "N") {
            Some(p) => p.value = v,
            None => self.props.push(Prop::new("N", &v)),
        }
        let full = parts.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        let fn_ = if self.is_company() || full.is_empty() { self.company().0 } else { full };
        self.set_text("FN", &fn_);
    }

    /// (company, department)
    pub fn company(&self) -> (String, String) {
        let c = self.get("ORG").map(|p| components(&p.value)).unwrap_or_default();
        (c.first().cloned().unwrap_or_default(), c.get(1..).map(|r| r.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default())
    }

    pub fn set_company(&mut self, company: &str, department: &str) {
        if self.company() == (company.trim().to_string(), department.trim().to_string()) {
            return;
        }
        let v = if department.trim().is_empty() { escape(company.trim()) } else { format!("{};{}", escape(company.trim()), escape(department.trim())) };
        self.props.retain(|p| p.name != "ORG");
        if !company.trim().is_empty() || !department.trim().is_empty() {
            self.props.push(Prop::new("ORG", &v));
        }
    }

    /// Shown as a company (Apple's X-ABShowAs:COMPANY).
    pub fn is_company(&self) -> bool {
        self.text("X-ABSHOWAS").eq_ignore_ascii_case("company")
    }

    pub fn set_is_company(&mut self, on: bool) {
        self.set_text("X-ABShowAs", if on { "COMPANY" } else { "" });
    }

    /// Labeled values of one kind: TEL, EMAIL, URL, X-ABDATE (with vCard
    /// 4 ANNIVERSARY), X-ABRELATEDNAMES (with RELATED), X-SOCIALPROFILE.
    pub fn fields(&self, name: &str) -> Vec<Field> {
        let extra: &[&str] = match name {
            "X-ABDATE" => &["ANNIVERSARY"],
            "X-ABRELATEDNAMES" => &["RELATED"],
            _ => &[],
        };
        self.props
            .iter()
            .filter(|p| p.name == name || extra.contains(&p.name.as_str()))
            .map(|p| {
                let mut v = p.text().trim().to_string();
                if name == "TEL" {
                    v = v.trim_start_matches("tel:").to_string();
                }
                if name == "X-ABDATE" {
                    v = date_text(&v, None).unwrap_or(v);
                }
                Field { label: self.label_of(p), value: v }
            })
            .filter(|f| !f.value.is_empty())
            .collect()
    }

    /// Preserve line order and parameters for unchanged values. Encode edits with Apple-compatible
    /// labels.
    pub fn set_fields(&mut self, name: &str, fields: &[Field]) {
        let also: &[&str] = match name {
            "X-ABDATE" => &["ANNIVERSARY"],
            "X-ABRELATEDNAMES" => &["RELATED"],
            _ => &[],
        };
        let fields: Vec<Field> = fields.iter().filter(|f| !f.value.trim().is_empty()).cloned().collect();
        if self.fields(name) == fields {
            return;
        }
        self.replace(name, also, fields.iter().map(|f| (f.label.clone(), f.value.trim().to_string(), escape(f.value.trim()))).collect());
    }

    pub fn postal(&self) -> Vec<Address> {
        self.all("ADR")
            .map(|p| {
                let c = components(&p.value);
                let g = |i: usize| c.get(i).cloned().unwrap_or_default();
                Address { label: self.label_of(p), pobox: g(0), ext: g(1), street: g(2), city: g(3), region: g(4), code: g(5), country: g(6) }
            })
            .filter(|a| !a.is_empty())
            .collect()
    }

    pub fn set_postal(&mut self, list: &[Address]) {
        let list: Vec<Address> = list.iter().filter(|a| !a.is_empty()).cloned().collect();
        if self.postal() == list {
            return;
        }
        let old = self.postal();
        let mut rows = vec![];
        for a in &list {
            // Reuse the original property when only its label changes.
            let key = old.iter().position(|o| Address { label: String::new(), ..o.clone() } == Address { label: String::new(), ..a.clone() });
            rows.push((a.label.clone(), key.map(|i| format!("#{i}")).unwrap_or_default(), a.value()));
        }
        self.replace("ADR", &[], rows);
    }

    /// Rebuild grouped properties while retaining original lines and their metadata when the label
    /// and value match.
    fn replace(&mut self, name: &str, also: &[&str], rows: Vec<(String, String, String)>) {
        let is_it = |p: &Prop| p.name == name || also.contains(&p.name.as_str());
        let first = self.props.iter().position(is_it).unwrap_or(self.props.len());
        // Keep grouped Apple metadata attached to the property it describes.
        let olds: Vec<(Prop, String, Vec<Prop>)> = self
            .props
            .iter()
            .filter(|p| is_it(p))
            .map(|p| {
                let mates = if p.group.is_empty() { vec![] } else { self.props.iter().filter(|q| q.group.eq_ignore_ascii_case(&p.group) && !is_it(q)).cloned().collect() };
                (p.clone(), self.label_of(p), mates)
            })
            .collect();
        let gone: Vec<String> = olds.iter().filter(|(p, _, _)| !p.group.is_empty()).map(|(p, _, _)| p.group.to_lowercase()).collect();
        self.props.retain(|p| !is_it(p) && (p.group.is_empty() || !gone.contains(&p.group.to_lowercase())));
        let mut used: Vec<usize> = vec![];
        let mut next = 1 + self.props.iter().filter_map(|p| p.group.strip_prefix("item").and_then(|n| n.parse::<usize>().ok())).chain(olds.iter().filter_map(|(p, _, _)| p.group.strip_prefix("item").and_then(|n| n.parse::<usize>().ok()))).max().unwrap_or(0);
        let mut out: Vec<Prop> = vec![];
        let adr_olds: Vec<usize> = (0..olds.len()).filter(|i| { let c = components(&olds[*i].0.value); c.iter().any(|s| !s.trim().is_empty()) }).collect();
        for (label, key, value) in rows {
            let hit = match key.strip_prefix('#').and_then(|k| k.parse::<usize>().ok()) {
                Some(k) => adr_olds.get(k).copied().filter(|i| olds[*i].1.eq_ignore_ascii_case(&label)),
                None => olds.iter().position(|(p, l, _)| l.eq_ignore_ascii_case(&label) && p.name == name && (p.value == value || p.text().trim().trim_start_matches("tel:") == crate::vcard::unescape(&value))),
            };
            if let Some(i) = hit.filter(|i| !used.contains(i)) {
                used.push(i);
                out.push(olds[i].0.clone());
                out.extend(olds[i].2.iter().cloned());
                continue;
            }
            let (types, ablabel) = label_params(name, &label);
            let mut p = Prop::new(name, &value);
            if name == "X-ABDATE" {
                p.value = date_text(&crate::vcard::unescape(&value), None).unwrap_or(value.clone());
            }
            if name == "X-SOCIALPROFILE" && !label.trim().is_empty() {
                p.params.push(("TYPE".into(), label.trim().to_lowercase()));
            }
            if !types.is_empty() {
                p.params.push(("TYPE".into(), types.join(",")));
            }
            match ablabel {
                Some(l) => {
                    p.group = format!("item{next}");
                    next += 1;
                    let mut lab = Prop::new("X-ABLabel", &escape(&l));
                    lab.group = p.group.clone();
                    out.push(p);
                    out.push(lab);
                }
                None => out.push(p),
            }
        }
        let at = first.min(self.props.len());
        self.props.splice(at..at, out);
    }

    /// Instant messaging: (service, handle) — IMPP, and the older X-AIM,
    /// X-JABBER… lines.
    pub fn ims(&self) -> Vec<Field> {
        let mut out = vec![];
        for p in &self.props {
            let legacy = match p.name.as_str() {
                "X-AIM" => "AIM",
                "X-JABBER" => "Jabber",
                "X-SKYPE" | "X-SKYPE-USERNAME" => "Skype",
                "X-ICQ" => "ICQ",
                "X-MSN" => "MSN",
                "X-YAHOO" => "Yahoo",
                "X-GOOGLE-TALK" | "X-GTALK" => "Google Talk",
                "X-QQ" => "QQ",
                "X-GADUGADU" => "Gadu-Gadu",
                "IMPP" => "",
                _ => continue,
            };
            let text = p.text().trim().to_string();
            let (scheme, handle) = text.split_once(':').filter(|(s, _)| !s.contains('@') && !s.contains(' ')).map(|(s, h)| (s.to_string(), h.to_string())).unwrap_or((String::new(), text.clone()));
            let service = if !legacy.is_empty() {
                legacy.to_string()
            } else if let Some(s) = Card::param(p, "X-SERVICE-TYPE") {
                s.trim_matches('"').to_string()
            } else {
                match scheme.as_str() {
                    "xmpp" => "Jabber".into(),
                    "skype" => "Skype".into(),
                    "aim" => "AIM".into(),
                    "msnim" => "MSN".into(),
                    "ymsgr" => "Yahoo".into(),
                    "icq" => "ICQ".into(),
                    "" => "other".into(),
                    s => s.to_string(),
                }
            };
            let f = Field { label: service, value: handle.trim_start_matches("//").to_string() };
            if !f.value.is_empty() && !out.contains(&f) {
                out.push(f);
            }
        }
        out
    }

    pub fn set_ims(&mut self, list: &[Field]) {
        let list: Vec<Field> = list.iter().filter(|f| !f.value.trim().is_empty()).cloned().collect();
        if self.ims() == list {
            return;
        }
        let old: Vec<Prop> = self.all("IMPP").cloned().collect();
        let first = self.props.iter().position(|p| p.name == "IMPP" || Card::is_legacy_im(&p.name)).unwrap_or(self.props.len());
        let groups: Vec<String> = self.props.iter().filter(|p| p.name == "IMPP" || Card::is_legacy_im(&p.name)).filter(|p| !p.group.is_empty()).map(|p| p.group.to_lowercase()).collect();
        self.props.retain(|p| p.name != "IMPP" && !Card::is_legacy_im(&p.name) && (p.group.is_empty() || !groups.contains(&p.group.to_lowercase())));
        let mut out = vec![];
        for f in list {
            let service = f.label.trim();
            let scheme = match service.to_lowercase().as_str() {
                "jabber" | "google talk" => "xmpp",
                "skype" => "skype",
                "aim" => "aim",
                "msn" => "msnim",
                "yahoo" => "ymsgr",
                "icq" => "aim",
                _ => "x-apple",
            };
            let value = format!("{scheme}:{}", escape(f.value.trim()));
            if let Some(p) = old.iter().find(|p| p.value == value) {
                out.push(p.clone());
                continue;
            }
            let mut p = Prop::new("IMPP", &value);
            if !service.is_empty() && service != "other" {
                p.params.push(("X-SERVICE-TYPE".into(), service.to_string()));
            }
            out.push(p);
        }
        let at = first.min(self.props.len());
        self.props.splice(at..at, out);
    }

    fn is_legacy_im(name: &str) -> bool {
        ["X-AIM", "X-JABBER", "X-SKYPE", "X-SKYPE-USERNAME", "X-ICQ", "X-MSN", "X-YAHOO", "X-GOOGLE-TALK", "X-GTALK", "X-QQ", "X-GADUGADU"].contains(&name)
    }

    fn param<'a>(p: &'a Prop, key: &str) -> Option<&'a str> {
        p.params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// The birthday: "1980-03-15", or "--03-15" without a year.
    pub fn birthday(&self) -> String {
        let Some(p) = self.get("BDAY") else { return String::new() };
        let omit = Card::param(p, "X-APPLE-OMIT-YEAR");
        date_text(p.text().trim(), omit).unwrap_or_else(|| p.text())
    }

    /// Sets the birthday ("1980-03-15", "03-15" or "--03-15"; empty: none).
    pub fn set_birthday(&mut self, s: &str) -> Result<(), String> {
        let s = s.trim();
        if s == self.birthday() {
            return Ok(());
        }
        self.props.retain(|p| p.name != "BDAY");
        if s.is_empty() {
            return Ok(());
        }
        let (year, m, d) = parse_date(s).ok_or_else(|| format!("{s}: use 1980-03-15, or 03-15 without a year"))?;
        let v4 = self.get("VERSION").is_some_and(|v| v.value.starts_with('4'));
        let p = match (year, v4) {
            (Some(y), _) => {
                let mut p = Prop::new("BDAY", &format!("{y:04}-{m:02}-{d:02}"));
                if !v4 {
                    p.params.push(("VALUE".into(), "date".into()));
                }
                p
            }
            (None, true) => Prop::new("BDAY", &format!("--{m:02}{d:02}")),
            (None, false) => {
                let mut p = Prop::new("BDAY", &format!("1604-{m:02}-{d:02}"));
                p.params.push(("X-APPLE-OMIT-YEAR".into(), "1604".into()));
                p
            }
        };
        self.props.push(p);
        Ok(())
    }

    /// Return the embedded photo bytes and MIME type. Skip remote photo URLs.
    pub fn photo(&self) -> Option<(Vec<u8>, String)> {
        let p = self.get("PHOTO")?;
        let v = p.value.trim();
        if let Some(rest) = v.strip_prefix("data:") {
            let (head, data) = rest.split_once(',')?;
            let mime = head.split(';').next().unwrap_or("image/jpeg").to_string();
            let bytes = base64::engine::general_purpose::STANDARD.decode(data.replace(['\r', '\n', ' '], "")).ok()?;
            return Some((bytes, mime));
        }
        let enc = Card::param(p, "ENCODING").unwrap_or("");
        if !(enc.eq_ignore_ascii_case("b") || enc.eq_ignore_ascii_case("base64")) {
            return None;
        }
        let t = p.types();
        let mime = format!("image/{}", t.iter().find(|x| *x != "pref").map(String::as_str).unwrap_or("jpeg"));
        let bytes = base64::engine::general_purpose::STANDARD.decode(v.replace(['\r', '\n', ' '], "")).ok()?;
        Some((bytes, mime))
    }

    /// Sets (or with None removes) the photo; `mime` like image/jpeg.
    pub fn set_photo(&mut self, photo: Option<(&[u8], &str)>) {
        self.props.retain(|p| p.name != "PHOTO");
        let Some((bytes, mime)) = photo else { return };
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let v4 = self.get("VERSION").is_some_and(|v| v.value.starts_with('4'));
        let p = if v4 {
            Prop::new("PHOTO", &format!("data:{mime};base64,{data}"))
        } else {
            let mut p = Prop::new("PHOTO", &data);
            p.params.push(("ENCODING".into(), "b".into()));
            p.params.push(("TYPE".into(), mime.trim_start_matches("image/").to_uppercase()));
            p
        };
        self.props.push(p);
    }
}

/// Accept compact or dashed vCard dates, including yearless dates, and ignore any time suffix.
pub fn parse_date(s: &str) -> Option<(Option<i32>, u32, u32)> {
    let s = s.split('T').next()?.trim();
    let digits = |x: &str| x.chars().all(|c| c.is_ascii_digit());
    let (y, rest) = if let Some(r) = s.strip_prefix("--") {
        (None, r.replace('-', ""))
    } else {
        let flat = s.replace('-', "");
        match flat.len() {
            8 => (Some(flat.get(..4)?.parse::<i32>().ok()?), flat.get(4..)?.to_string()),
            4 if s.contains('-') => (None, flat),
            _ => return None,
        }
    };
    if rest.len() != 4 || !digits(&rest) {
        return None;
    }
    let (m, d): (u32, u32) = (rest[..2].parse().ok()?, rest[2..].parse().ok()?);
    let max = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    ((1..=12).contains(&m) && d >= 1 && d <= max[(m - 1) as usize]).then_some((y, m, d))
}

/// A date as shown: "1980-03-15", or "--03-15" (no year, or Apple's
/// omitted year).
fn date_text(s: &str, omit_year: Option<&str>) -> Option<String> {
    let (y, m, d) = parse_date(s)?;
    Some(match y {
        Some(y) if omit_year.is_none_or(|o| o.trim_matches('"').parse::<i32>().ok() != Some(y)) => format!("{y:04}-{m:02}-{d:02}"),
        _ => format!("--{m:02}-{d:02}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcard::parse;

    // Match the grouped labels emitted by Apple Contacts.
    const APPLE: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Apple Inc.//macOS 15.0//EN\r\nN:Appleseed;John;Q.;Dr.;Jr.\r\nFN:Dr. John Q. Appleseed Jr.\r\nNICKNAME:Johnny\r\nX-PHONETIC-FIRST-NAME:Jon\r\nORG:Apple Inc.;Engineering\r\nTITLE:Engineer\r\nitem1.EMAIL;type=INTERNET;type=pref:john@example.com\r\nitem1.X-ABLabel:_$!<Other>!$_\r\nEMAIL;type=INTERNET;type=WORK:jq@apple.example\r\nTEL;type=CELL;type=VOICE;type=pref:+1 555 0100\r\nTEL;type=IPHONE;type=CELL;type=VOICE:+1 555 0101\r\nTEL;type=HOME;type=FAX:+1 555 0102\r\nitem2.TEL:+1 555 0103\r\nitem2.X-ABLabel:boat\r\nitem3.ADR;type=HOME;type=pref:;;1 Infinite Loop\\nSuite 2;Cupertino;CA;95014;USA\r\nitem3.X-ABADR:us\r\nitem4.URL;type=pref:https://example.com\r\nitem4.X-ABLabel:_$!<HomePage>!$_\r\nBDAY;X-APPLE-OMIT-YEAR=1604:1604-03-15\r\nitem5.X-ABDATE;type=pref:2010-06-12\r\nitem5.X-ABLabel:_$!<Anniversary>!$_\r\nitem6.X-ABRELATEDNAMES;type=pref:Jane Appleseed\r\nitem6.X-ABLabel:_$!<Spouse>!$_\r\nIMPP;X-SERVICE-TYPE=Skype;type=HOME;type=pref:skype:johnny\r\nX-SOCIALPROFILE;type=twitter:https://twitter.com/johnny\r\nPHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ\r\nNOTE:Met at WWDC\r\nUID:apple-1\r\nEND:VCARD\r\n";

    #[test]
    fn reads_apple_fields() {
        let c = parse(APPLE).unwrap();
        assert_eq!(c.name_parts(), ["Dr.", "John", "Q.", "Appleseed", "Jr."].map(String::from));
        assert_eq!(c.company(), ("Apple Inc.".into(), "Engineering".into()));
        assert_eq!(c.fields("EMAIL"), vec![Field::new("other", "john@example.com"), Field::new("work", "jq@apple.example")]);
        assert_eq!(
            c.fields("TEL").iter().map(|f| f.label.as_str()).collect::<Vec<_>>(),
            vec!["mobile", "iPhone", "home fax", "boat"]
        );
        let a = &c.postal()[0];
        assert_eq!((a.label.as_str(), a.street.as_str(), a.city.as_str(), a.code.as_str()), ("home", "1 Infinite Loop\nSuite 2", "Cupertino", "95014"));
        assert_eq!(c.fields("URL"), vec![Field::new("homepage", "https://example.com")]);
        assert_eq!(c.birthday(), "--03-15");
        assert_eq!(c.fields("X-ABDATE"), vec![Field::new("anniversary", "2010-06-12")]);
        assert_eq!(c.fields("X-ABRELATEDNAMES"), vec![Field::new("spouse", "Jane Appleseed")]);
        assert_eq!(c.ims(), vec![Field::new("Skype", "johnny")]);
        assert_eq!(c.fields("X-SOCIALPROFILE"), vec![Field::new("twitter", "https://twitter.com/johnny")]);
        assert_eq!(c.photo().unwrap().1, "image/jpeg");
    }

    #[test]
    fn edits_keep_what_wasnt_touched() {
        let mut c = parse(APPLE).unwrap();
        let before = c.to_string();
        for k in ["EMAIL", "TEL", "URL", "X-ABDATE", "X-ABRELATEDNAMES", "X-SOCIALPROFILE"] {
            let f = c.fields(k);
            c.set_fields(k, &f);
        }
        c.set_postal(&c.postal());
        c.set_ims(&c.ims());
        c.set_birthday("--03-15").unwrap();
        assert_eq!(c.to_string(), before);
        // Adding a labeled property must preserve the originals.
        let mut e = c.fields("EMAIL");
        e.push(Field::new("school", "j@uni.example"));
        e[1].label = "home".into();
        c.set_fields("EMAIL", &e);
        let s = c.to_string();
        assert!(s.contains("item1.EMAIL;TYPE=INTERNET;TYPE=pref:john@example.com\r\nitem1.X-ABLABEL:_$!<Other>!$_"), "{s}");
        assert!(s.contains("EMAIL;TYPE=INTERNET,HOME:jq@apple.example"), "{s}");
        assert!(s.contains("item7.EMAIL;TYPE=INTERNET:j@uni.example\r\nitem7.X-ABLABEL:school"), "{s}");
        assert_eq!(parse(&s).unwrap().fields("EMAIL")[2], Field::new("school", "j@uni.example"));
        // Removing the address also removes its grouped country metadata.
        c.set_postal(&[]);
        assert!(!c.to_string().contains("X-ABADR") && c.postal().is_empty());
        c.set_fields("TEL", &[Field::new("work fax", "1"), Field::new("other", "2"), Field::new("main", "3")]);
        let t: Vec<String> = parse(&c.to_string()).unwrap().fields("TEL").into_iter().map(|f| f.label).collect();
        assert_eq!(t, ["work fax", "other", "main"]);
        assert!(!c.to_string().contains("boat"));
    }

    #[test]
    fn names_dates_photos() {
        let mut c = Card::new("u1", "x");
        c.set_company("Acme", "");
        c.set_name_parts(&["".into(), "Ann".into(), "".into(), "Lee".into(), "".into()]);
        assert_eq!(c.text("FN"), "Ann Lee");
        c.set_is_company(true);
        c.set_name_parts(&c.name_parts());
        assert_eq!(c.text("FN"), "Acme");
        c.set_birthday("1980-03-15").unwrap();
        assert!(c.to_string().contains("BDAY;VALUE=date:1980-03-15"));
        c.set_birthday("12-25").unwrap();
        assert_eq!(c.birthday(), "--12-25");
        assert!(c.set_birthday("02-30").is_err());
        c.set_photo(Some((b"\xff\xd8jpeg", "image/jpeg")));
        assert_eq!(parse(&c.to_string()).unwrap().photo().unwrap(), (b"\xff\xd8jpeg".to_vec(), "image/jpeg".to_string()));
        let v4 = parse("BEGIN:VCARD\nVERSION:4.0\nFN:X\nBDAY:--0704\nANNIVERSARY:20100612\nPHOTO:https://tracker.example/x.jpg\nEND:VCARD\n").unwrap();
        assert_eq!(v4.birthday(), "--07-04");
        assert_eq!(v4.fields("X-ABDATE"), vec![Field::new("anniversary", "2010-06-12")]);
        assert!(v4.photo().is_none(), "a photo by URL is never fetched");
        let legacy = parse("BEGIN:VCARD\nVERSION:3.0\nFN:X\nX-JABBER;type=HOME:me@jabber.example\nX-AIM:aimme\nEND:VCARD\n").unwrap();
        assert_eq!(legacy.ims(), vec![Field::new("Jabber", "me@jabber.example"), Field::new("AIM", "aimme")]);
        let mut l2 = legacy.clone();
        l2.set_ims(&[Field::new("Jabber", "me@jabber.example")]);
        assert!(l2.to_string().contains("IMPP;X-SERVICE-TYPE=Jabber:xmpp:me@jabber.example") && !l2.to_string().contains("X-AIM"));
    }
}
