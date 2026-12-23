//! Contact card in the Form global: names, photo, labelled values.
use crate::ui::contacts::{self as area, Form, Offer, PersonCard, Section, Shown, ValueRow};
use slint::{Image, Model, ModelRc, SharedPixelBuffer, SharedString, VecModel};
use std::{cell::RefCell, io::Cursor, path::Path, rc::Rc};
use thurn_app::people::{displayed_name_parts, store_name};
use thurn_ical::{contact::{self, Address, Field}, vcard::Card};

const CUSTOM: &str = "Custom…";
const ADDRESS: usize = 2;
/// vCard name, heading, placeholder.
const SECTIONS: [(&str, &str, &str); 8] = [
    ("EMAIL", "Email", "address"),
    ("TEL", "Phone", "number"),
    ("ADR", "Address", "street"),
    ("URL", "Web page", "https://…"),
    ("X-ABDATE", "Date", "2010-06-12"),
    ("X-ABRELATEDNAMES", "Related name", "name"),
    ("IMPP", "Instant message", "user name"),
    ("X-SOCIALPROFILE", "Social profile", "user name or link"),
];

/// Bytes and MIME type.
type Photo = Rc<(Vec<u8>, String)>;

/// Everything the user can edit, also values that do not fit in a card yet.
#[derive(PartialEq)]
pub struct Snapshot { card: PersonCard, rows: Vec<Vec<ValueRow>>, photo: Option<Photo> }

#[derive(Default)]
pub struct PersonForm {
    rows: [Rc<VecModel<ValueRow>>; SECTIONS.len()],
    photo: RefCell<Option<Photo>>,
}

fn new_row(kind: &str, label: &str, value: &str) -> ValueRow {
    let mut labels: Vec<String> = contact::labels(kind).iter().map(|s| s.to_string()).collect();
    if !label.is_empty() && !labels.iter().any(|l| l.eq_ignore_ascii_case(label)) { labels.push(label.into()); }
    let index = labels.iter().position(|l| l.eq_ignore_ascii_case(label)).unwrap_or(0);
    labels.push(CUSTOM.into());
    ValueRow { label: index as i32, labels: crate::addresses::strings(labels), value: value.into(), ..Default::default() }
}

fn default_label(kind: &str) -> &'static str { contact::labels(kind).first().copied().unwrap_or("other") }

fn label_of(row: &ValueRow) -> String {
    if row.custom { return row.own.trim().into(); }
    row.labels.row_data(row.label as usize).unwrap_or_default().into()
}

fn picture(photo: &Photo) -> Option<Image> {
    let pixels = image::load_from_memory(&photo.0).ok()?.to_rgba8();
    Some(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height())))
}

/// Every exported card holds a copy, so limit the size.
pub fn read_photo(path: &Path) -> Result<Vec<u8>, String> {
    use image::ImageDecoder;
    let read = || -> image::ImageResult<Vec<u8>> {
        let mut decoder = image::ImageReader::open(path)?.with_guessed_format()?.into_decoder()?;
        let turn = decoder.orientation()?;
        let mut picture = image::DynamicImage::from_decoder(decoder)?;
        picture.apply_orientation(turn);
        if picture.width().max(picture.height()) > 512 { picture = picture.resize(512, 512, image::imageops::FilterType::Triangle); }
        let mut out = Cursor::new(Vec::new());
        picture.to_rgb8().write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 88))?;
        Ok(out.into_inner())
    };
    read().map_err(|e| e.to_string())
}

impl PersonForm {
    pub fn attach(&self, form: &Form<'_>) {
        form.set_sections(ModelRc::new(VecModel::from_iter(SECTIONS.iter().zip(&self.rows).map(|((kind, title, hint), rows)| Section {
            kind: (*kind).into(), title: (*title).into(), hint: (*hint).into(), rows: rows.clone().into(),
        }))));
    }

    pub fn set_photo(&self, form: &Form<'_>, photo: Option<(Vec<u8>, String)>) {
        let photo = photo.map(Rc::new);
        form.set_photo(photo.as_ref().and_then(picture).unwrap_or_default());
        let mut shown = form.get_shown();
        shown.photo = photo.is_some();
        form.set_shown(shown);
        self.photo.replace(photo);
        self.offer(form);
    }

    /// Menu entries for the fields not on screen yet.
    fn offer(&self, form: &Form<'_>) {
        let s = form.get_shown();
        let mut offers = vec![];
        let mut add = |hidden: bool, name: &str, title: &str| if hidden { offers.push(Offer { name: name.into(), title: title.into() }); };
        add(!s.photo, "photo", "Photo");
        add(!s.prefix, "prefix", "Prefix");
        add(!s.middle, "middle", "Middle name");
        add(!s.suffix, "suffix", "Suffix");
        add(!s.department, "department", "Department");
        add(!s.job, "job", "Job title");
        add(!s.names, "nickname", "Other names");
        for ((kind, title, _), rows) in SECTIONS.iter().zip(&self.rows) { add(rows.row_count() == 0, kind, title); }
        add(!s.birthday, "birthday", "Birthday");
        add(!s.note, "note", "Note");
        form.set_offers(ModelRc::new(VecModel::from(offers)));
    }

    /// Show one more field with the focus in it.
    pub fn add(&self, form: &Form<'_>, name: &str) {
        focus(form, name);
        let mut shown = form.get_shown();
        match name {
            "photo" => shown.photo = true,
            "prefix" => shown.prefix = true,
            "middle" => shown.middle = true,
            "suffix" => shown.suffix = true,
            "department" => shown.department = true,
            "job" => shown.job = true,
            "nickname" => { shown.names = true; form.set_names_open(true); }
            "birthday" => shown.birthday = true,
            "note" => shown.note = true,
            kind => if let Some(i) = SECTIONS.iter().position(|s| s.0 == kind) { self.rows[i].push(new_row(kind, default_label(kind), "")); },
        }
        form.set_shown(shown);
        self.offer(form);
    }

    pub fn remove(&self, form: &Form<'_>, section: usize, row: usize) {
        if let Some(rows) = self.rows.get(section) && row < rows.row_count() { rows.remove(row); }
        self.offer(form);
    }

    pub fn load(&self, form: &Form<'_>, card: &Card, new: bool) {
        let text = |name: &str| SharedString::from(card.text(name));
        let [prefix, first, middle, last, suffix] = displayed_name_parts(card).map(SharedString::from);
        let (company, department) = card.company();
        let person = PersonCard {
            prefix, first, middle, last, suffix,
            company: company.into(), department: department.into(), job: text("TITLE"), company_card: card.is_company(),
            nickname: text("NICKNAME"), maiden: text("X-MAIDENNAME"),
            phonetic_first: text("X-PHONETIC-FIRST-NAME"), phonetic_last: text("X-PHONETIC-LAST-NAME"),
            birthday: card.birthday().into(), note: text("NOTE"),
        };
        let p = &person;
        let names = [&p.nickname, &p.maiden, &p.phonetic_first, &p.phonetic_last].iter().any(|t| !t.is_empty());
        form.set_shown(Shown {
            photo: false, prefix: !p.prefix.is_empty(), middle: !p.middle.is_empty(), suffix: !p.suffix.is_empty(),
            department: !p.department.is_empty(), job: !p.job.is_empty(), names,
            birthday: !p.birthday.is_empty(), note: !p.note.is_empty(),
        });
        form.set_names_open(names);
        form.set_card(person);
        for ((kind, ..), rows) in SECTIONS.iter().zip(&self.rows) {
            let field = |f: Field| new_row(kind, &f.label, &f.value);
            let mut list: Vec<_> = match *kind {
                "ADR" => card.postal().into_iter().map(|a| ValueRow {
                    city: a.city.into(), region: a.region.into(), code: a.code.into(), country: a.country.into(),
                    pobox: a.pobox.into(), ext: a.ext.into(), ..new_row(kind, &a.label, &a.street.replace('\n', " / "))
                }).collect(),
                "IMPP" => card.ims().into_iter().map(field).collect(),
                _ => card.fields(kind).into_iter().map(field).collect(),
            };
            if new && *kind == "EMAIL" && list.is_empty() { list.push(new_row(kind, default_label(kind), "")); }
            rows.set_vec(list);
        }
        self.set_photo(form, card.photo());
    }

    pub fn display_name(&self, form: &Form<'_>) -> String {
        let c = form.get_card();
        [c.prefix, c.first, c.middle, c.last, c.suffix, c.company, c.nickname].into_iter()
            .find(|t| !t.trim().is_empty()).map_or("this contact".into(), Into::into)
    }

    pub fn snapshot(&self, form: &Form<'_>) -> Snapshot {
        Snapshot {
            card: form.get_card(),
            rows: self.rows.iter().map(|rows| rows.iter().collect()).collect(),
            photo: self.photo.borrow().clone(),
        }
    }

    /// Change only what the form shows. The rest of the vCard stays.
    pub fn store(&self, form: &Form<'_>, card: &mut Card) -> Result<(), String> {
        let c = form.get_card();
        let parts = [&c.prefix, &c.first, &c.middle, &c.last, &c.suffix].map(|t| t.trim().to_owned());
        let company = c.company.trim();
        if parts.iter().all(|p| p.is_empty()) && company.is_empty() { return Err("give it a name or a company".into()); }
        store_name(card, &parts, company, c.department.trim(), c.company_card && !company.is_empty());
        for (name, value) in [("TITLE", &c.job), ("NICKNAME", &c.nickname), ("X-MAIDENNAME", &c.maiden),
            ("X-PHONETIC-FIRST-NAME", &c.phonetic_first), ("X-PHONETIC-LAST-NAME", &c.phonetic_last)] { card.set_text(name, value.trim()); }
        let text = |s: &SharedString| s.trim().to_owned();
        for ((kind, ..), rows) in SECTIONS.iter().zip(&self.rows) {
            let list: Vec<_> = rows.iter().map(|r| Field { label: label_of(&r), value: text(&r.value) }).collect();
            match *kind {
                "ADR" => card.set_postal(&self.rows[ADDRESS].iter().map(|r| Address {
                    label: label_of(&r),
                    street: r.value.split(" / ").map(str::trim).collect::<Vec<_>>().join("\n"),
                    city: text(&r.city), region: text(&r.region), code: text(&r.code), country: text(&r.country),
                    pobox: r.pobox.into(), ext: r.ext.into(),
                }).collect::<Vec<_>>()),
                "IMPP" => card.set_ims(&list),
                _ => {
                    for f in list.iter().filter(|f| !f.value.is_empty()) {
                        if *kind == "EMAIL" && !f.value.contains('@') { return Err(format!("{}: not an email address", f.value)); }
                        if *kind == "X-ABDATE" && contact::parse_date(&f.value).is_none() { return Err(format!("{}: use a date like 2010-06-12", f.value)); }
                    }
                    card.set_fields(kind, &list);
                }
            }
        }
        card.set_birthday(&c.birthday)?;
        card.set_text("NOTE", c.note.trim());
        let photo = self.photo.borrow().clone();
        if card.photo().as_ref() != photo.as_deref() { card.set_photo(photo.as_ref().map(|p| (p.0.as_slice(), p.1.as_str()))); }
        Ok(())
    }
}

/// Focus a field by name, now or once it appears. "" cancels.
pub fn focus(form: &area::Form<'_>, name: &str) {
    form.set_focus(name.into());
    form.set_focus_rev(form.get_focus_rev() + 1);
}
