//! Edit contact names, organizations, photos, notes, and labeled contact details. Labels
//! can be predefined or custom.

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use thurn_ical::contact::{self, Address, Field};
use thurn_ical::vcard::Card;
use std::cell::RefCell;
use std::rc::Rc;

/// A label: one of the usual ones, or your own words.
#[derive(Clone)]
struct LabelPick {
    root: gtk::Box,
    dd: gtk::DropDown,
    own: gtk::Entry,
    choices: Rc<Vec<String>>,
}

const CUSTOM: &str = "Custom…";

impl LabelPick {
    fn new(kind: &str, label: &str) -> LabelPick {
        let mut choices: Vec<String> = contact::labels(kind).iter().map(|s| s.to_string()).collect();
        if !label.is_empty() && !choices.iter().any(|c| c.eq_ignore_ascii_case(label)) {
            choices.push(label.to_string());
        }
        choices.push(CUSTOM.into());
        let refs: Vec<&str> = choices.iter().map(String::as_str).collect();
        let dd = gtk::DropDown::from_strings(&refs);
        dd.set_selected(choices.iter().position(|c| c.eq_ignore_ascii_case(label)).unwrap_or(0) as u32);
        let own = gtk::Entry::builder().placeholder_text("label").width_chars(10).visible(false).build();
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.set_size_request(130, -1);
        root.set_hexpand(false);
        root.set_valign(gtk::Align::Start);
        dd.set_hexpand(true);
        own.set_hexpand(true);
        own.set_width_chars(8);
        root.append(&dd);
        root.append(&own);
        let choices = Rc::new(choices);
        let (c2, o2) = (choices.clone(), own.clone());
        dd.connect_selected_notify(move |d| {
            if c2.get(d.selected() as usize).is_some_and(|c| c == CUSTOM) {
                d.set_visible(false);
                o2.set_visible(true);
                o2.grab_focus();
            }
        });
        LabelPick { root, dd, own, choices }
    }

    fn label(&self) -> String {
        if WidgetExt::is_visible(&self.own) {
            return self.own.text().trim().to_string();
        }
        self.choices.get(self.dd.selected() as usize).cloned().unwrap_or_default()
    }
}

struct Row {
    root: gtk::Box,
    label: LabelPick,
    value: gtk::Entry,
    /// addresses: city, region, code, country (value is the street)
    more: Vec<gtk::Entry>,
    /// Preserve address components omitted from the editor.
    old: Option<Address>,
}

/// A kind of labeled value: its rows and an "add" button.
struct Section {
    kind: &'static str,
    container: gtk::Box,
    rows_box: gtk::Box,
    rows: RefCell<Vec<Row>>,
    hint: &'static str,
}

pub struct ContactForm {
    pub widget: gtk::Box,
    photo_col: gtk::Box,
    birthday_row: gtk::Box,
    notes: gtk::Box,
    add_field: gtk::MenuButton,
    photo: gtk::Picture,
    photo_data: RefCell<Option<(Vec<u8>, String)>>,
    remove_photo: gtk::Button,
    /// prefix, first, middle, last, suffix
    parts: [gtk::Entry; 5],
    nickname: gtk::Entry,
    maiden: gtk::Entry,
    phonetic_first: gtk::Entry,
    phonetic_last: gtk::Entry,
    more_names: gtk::Expander,
    company: gtk::Entry,
    department: gtk::Entry,
    job: gtk::Entry,
    company_card: gtk::CheckButton,
    sections: Vec<Rc<Section>>,
    birthday: gtk::Entry,
    note: gtk::TextView,
}

fn entry(placeholder: &str) -> gtk::Entry {
    let entry = gtk::Entry::builder().placeholder_text(placeholder).tooltip_text(placeholder).hexpand(true).build();
    entry.update_property(&[gtk::accessible::Property::Label(placeholder)]);
    entry
}

fn heading(text: &str) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).css_classes(["dim"]).build()
}

fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b.update_property(&[gtk::accessible::Property::Label(tip)]);
    b.add_css_class("flat");
    b
}

// The menu offers only fields that are not already visible. Repeated
// fields have their own + button once the section is open.
fn offer(menu: &gtk::Box, title: &str, field: &impl IsA<gtk::Widget>, show: impl Fn() + 'static) {
    let button = gtk::Button::builder().label(title).css_classes(["flat"]).build();
    field.bind_property("visible", &button, "visible").invert_boolean().sync_create().build();
    button.connect_clicked(move |b| {
        if let Some(popover) = b.ancestor(gtk::Popover::static_type()).and_downcast::<gtk::Popover>() {
            popover.popdown();
        }
        show();
    });
    menu.append(&button);
}

impl ContactForm {
    pub fn new(window: &gtk::Window) -> Rc<ContactForm> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 1);
        let choices = gtk::ScrolledWindow::builder().child(&menu).propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never).max_content_height(310).build();
        let popover = gtk::Popover::builder().child(&choices).build();
        let add_field = gtk::MenuButton::builder().label("Add Field").popover(&popover).halign(gtk::Align::Start).build();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let photo = gtk::Picture::builder().width_request(84).height_request(84).can_shrink(true).content_fit(gtk::ContentFit::Cover).build();
        photo.add_css_class("frame");
        let photo_col = gtk::Box::new(gtk::Orientation::Vertical, 2);
        photo_col.append(&photo);
        let pb = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let choose = icon_button("document-open-symbolic", "Choose a photo");
        let remove_photo = icon_button("edit-delete-symbolic", "Remove the photo");
        pb.append(&choose);
        pb.append(&remove_photo);
        pb.set_halign(gtk::Align::Center);
        photo_col.append(&pb);
        top.append(&photo_col);
        let (col, select) = (photo_col.clone(), choose.clone());
        offer(&menu, "Photo", &photo_col, move || { col.set_visible(true); select.emit_clicked(); });
        let names = gtk::Grid::builder().row_spacing(6).column_spacing(12).hexpand(true).build();
        let parts = [entry("Prefix"), entry("First"), entry("Middle"), entry("Last"), entry("Suffix")];
        for p in [&parts[0], &parts[2], &parts[4]] {
            p.set_width_chars(6);
        }
        names.attach(&parts[1], 0, 0, 2, 1);
        names.attach(&parts[3], 2, 0, 2, 1);
        names.attach(&parts[0], 0, 1, 1, 1);
        names.attach(&parts[2], 1, 1, 2, 1);
        names.attach(&parts[4], 3, 1, 1, 1);
        let company = entry("Company");
        let department = entry("Department");
        let job = entry("Job title");
        names.attach(&company, 0, 2, 2, 1);
        names.attach(&job, 0, 3, 2, 1);
        let company_card = gtk::CheckButton::with_label("Company card");
        company_card.set_tooltip_text(Some("Display and sort by company name"));
        names.attach(&company_card, 2, 2, 2, 1);
        names.attach(&department, 2, 3, 2, 1);
        for (title, field) in [("Prefix", &parts[0]), ("Middle name", &parts[2]), ("Suffix", &parts[4]), ("Department", &department), ("Job title", &job)] {
            let e = field.clone();
            offer(&menu, title, field, move || { e.set_visible(true); e.grab_focus(); });
        }
        top.append(&names);
        widget.append(&top);
        let nickname = entry("Nickname");
        let maiden = entry("Maiden name");
        let phonetic_first = entry("Phonetic first name");
        let phonetic_last = entry("Phonetic last name");
        let mg = gtk::Grid::builder().row_spacing(6).column_spacing(12).margin_top(4).build();
        mg.attach(&nickname, 0, 0, 1, 1);
        mg.attach(&maiden, 1, 0, 1, 1);
        mg.attach(&phonetic_first, 0, 1, 1, 1);
        mg.attach(&phonetic_last, 1, 1, 1, 1);
        let more_names = gtk::Expander::builder().label("Nickname, maiden and phonetic names").child(&mg).build();
        widget.append(&more_names);
        let (more, first) = (more_names.clone(), nickname.clone());
        offer(&menu, "Other names", &more_names, move || {
            more.set_visible(true);
            more.set_expanded(true);
            first.grab_focus();
        });
        let mut sections = vec![];
        for (kind, title, hint) in [
            ("EMAIL", "Email", "address"),
            ("TEL", "Phone", "number"),
            ("ADR", "Address", "street"),
            ("URL", "Web page", "https://…"),
            ("X-ABDATE", "Date", "2010-06-12"),
            ("X-ABRELATEDNAMES", "Related name", "name"),
            ("IMPP", "Instant message", "user name"),
            ("X-SOCIALPROFILE", "Social profile", "user name or link"),
        ] {
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            head.append(&heading(title));
            let add = icon_button("list-add-symbolic", &format!("Add {}", title.to_lowercase()));
            head.append(&add);
            let rows_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let s = Rc::new(Section { container: b.clone(), kind, rows_box: rows_box.clone(), rows: RefCell::new(vec![]), hint });
            let w = Rc::downgrade(&s);
            add.connect_clicked(move |_| {
                if let Some(s) = w.upgrade() {
                    let label = contact::labels(s.kind).first().copied().unwrap_or("other");
                    Self::add_row(&s, label, "", None);
                    if let Some(r) = s.rows.borrow().last() {
                        r.value.grab_focus();
                    }
                }
            });
            offer(&menu, title, &b, move || add.emit_clicked());
            b.append(&head);
            b.append(&rows_box);
            widget.append(&b);
            sections.push(s);
        }
        let birthday = gtk::Entry::builder().placeholder_text("1980-03-15, or 03-15 without a year").width_chars(28).build();
        let bb = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bb.append(&heading("Birthday"));
        bb.append(&birthday);
        widget.append(&bb);
        let (row, date) = (bb.clone(), birthday.clone());
        offer(&menu, "Birthday", &bb, move || { row.set_visible(true); date.grab_focus(); });
        let note = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).accepts_tab(false).top_margin(4).bottom_margin(4).left_margin(6).right_margin(6).build();
        let notes = gtk::Box::new(gtk::Orientation::Vertical, 4);
        notes.append(&heading("Note"));
        notes.append(&gtk::ScrolledWindow::builder().child(&note).min_content_height(66).has_frame(true).build());
        widget.append(&notes);
        let (row, text) = (notes.clone(), note.clone());
        offer(&menu, "Note", &notes, move || { row.set_visible(true); text.grab_focus(); });
        widget.append(&add_field);
        let me = Rc::new(ContactForm {
            widget, photo_col, birthday_row: bb, notes, add_field,
            photo,
            photo_data: RefCell::new(None),
            remove_photo: remove_photo.clone(),
            parts,
            nickname,
            maiden,
            phonetic_first,
            phonetic_last,
            more_names,
            company,
            department,
            job,
            company_card,
            sections,
            birthday,
            note,
        });
        let w = Rc::downgrade(&me);
        remove_photo.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.show_photo(None);
            }
        });
        let (w, win) = (Rc::downgrade(&me), window.downgrade());
        choose.connect_clicked(move |_| {
            let Some(win) = win.upgrade() else { return };
            let filter = gtk::FileFilter::new();
            filter.add_pixbuf_formats();
            filter.set_name(Some("Images"));
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let dlg = gtk::FileDialog::builder().title("Choose a Photo").filters(&filters).modal(true).build();
            let w = w.clone();
            dlg.open(Some(&win), gio::Cancellable::NONE, move |r| {
                let (Some(me), Ok(file)) = (w.upgrade(), r) else { return };
                let Some(path) = file.path() else { return };
                // Limit embedded photo size because each exported card includes a copy.
                let pic = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(&path, 512, 512, true).and_then(|p| p.save_to_bufferv("jpeg", &[("quality", "88")]));
                match pic {
                    Ok(bytes) => me.show_photo(Some((bytes, "image/jpeg".into()))),
                    Err(e) => gtk::AlertDialog::builder().message("That picture can't be used").detail(e.to_string()).build().show(me.widget.root().and_downcast_ref::<gtk::Window>()),
                }
            });
        });
        me
    }

    fn show_photo(&self, photo: Option<(Vec<u8>, String)>) {
        let tex = photo.as_ref().and_then(|(b, _)| gdk::Texture::from_bytes(&glib::Bytes::from(b)).ok());
        self.photo_col.set_visible(photo.is_some());
        self.photo.set_paintable(tex.as_ref());
        self.remove_photo.set_sensitive(photo.is_some());
        *self.photo_data.borrow_mut() = photo;
    }

    fn add_row(s: &Rc<Section>, label: &str, value: &str, adr: Option<&Address>) {
        s.container.set_visible(true);
        let pick = LabelPick::new(s.kind, label);
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        root.append(&pick.root);
        let value_e = gtk::Entry::builder().placeholder_text(s.hint).text(value).hexpand(true).build();
        let mut more = vec![];
        if s.kind == "ADR" {
            let a = adr.cloned().unwrap_or_default();
            value_e.set_text(&a.street.replace('\n', " / "));
            value_e.set_tooltip_text(Some("Street (\" / \" between lines)"));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 4);
            col.set_hexpand(true);
            col.append(&value_e);
            let line = gtk::Grid::builder().row_spacing(4).column_spacing(4).build();
            for (i, (ph, v)) in [("City", &a.city), ("State", &a.region), ("ZIP", &a.code), ("Country", &a.country)].into_iter().enumerate() {
                let e = gtk::Entry::builder().placeholder_text(ph).text(v.as_str()).width_chars(6).hexpand(true).build();
                line.attach(&e, i as i32 % 2, i as i32 / 2, 1, 1);
                more.push(e);
            }
            col.append(&line);
            root.append(&col);
        } else {
            root.append(&value_e);
        }
        let minus = icon_button("list-remove-symbolic", "Remove");
        minus.set_valign(gtk::Align::Start);
        root.append(&minus);
        s.rows_box.append(&root);
        let w = Rc::downgrade(s);
        let r2 = root.downgrade();
        minus.connect_clicked(move |_| {
            if let (Some(s), Some(r2)) = (w.upgrade(), r2.upgrade()) {
                s.rows_box.remove(&r2);
                s.rows.borrow_mut().retain(|r| r.root != r2);
                s.container.set_visible(!s.rows.borrow().is_empty());
            }
        });
        s.rows.borrow_mut().push(Row { root, label: pick, value: value_e, more, old: adr.cloned() });
    }

    fn displayed_name_parts(card: &Card) -> [String; 5] {
        let mut parts = card.name_parts();
        if parts.iter().all(|p| p.is_empty()) && !card.is_company() {
            // Fall back to the display name when a card lacks a structured name.
            let n = card.name();
            let mut w: Vec<&str> = n.split_whitespace().collect();
            if let Some(last) = (w.len() > 1).then(|| w.pop()).flatten() {
                parts[3] = last.to_string();
            }
            parts[1] = w.join(" ");
        }
        parts
    }

    fn store_name(card: &mut Card, parts: &[String; 5], company: &str, department: &str, is_company: bool) {
        let name_changed = parts != &Self::displayed_name_parts(card)
            || is_company != card.is_company()
            || (is_company && company != card.company().0)
            || card.text("FN").is_empty();
        card.set_company(company, department);
        card.set_is_company(is_company);
        if name_changed {
            card.set_name_parts(parts);
        }
    }

    pub fn focus_name(&self) { self.parts[1].grab_focus(); }

    pub fn load(&self, card: &Card, new: bool) {
        self.add_field.popdown();
        self.show_photo(card.photo());
        for (e, v) in self.parts.iter().zip(Self::displayed_name_parts(card).iter()) {
            e.set_text(v);
        }
        self.nickname.set_text(&card.text("NICKNAME"));
        self.maiden.set_text(&card.text("X-MAIDENNAME"));
        self.phonetic_first.set_text(&card.text("X-PHONETIC-FIRST-NAME"));
        self.phonetic_last.set_text(&card.text("X-PHONETIC-LAST-NAME"));
        self.more_names.set_expanded([&self.nickname, &self.maiden, &self.phonetic_first, &self.phonetic_last].iter().any(|e| !e.text().is_empty()));
        let (c, d) = card.company();
        self.company.set_text(&c);
        self.department.set_text(&d);
        self.job.set_text(&card.text("TITLE"));
        self.company_card.set_active(card.is_company());
        self.more_names.set_visible(self.more_names.is_expanded());
        for field in [&self.parts[0], &self.parts[2], &self.parts[4], &self.department, &self.job] {
            field.set_visible(!field.text().is_empty());
        }
        for s in &self.sections {
            s.container.set_visible(false);
            crate::dialogs::clear_box(&s.rows_box);
            s.rows.borrow_mut().clear();
            match s.kind {
                "ADR" => {
                    for a in card.postal() {
                        Self::add_row(s, &a.label, "", Some(&a));
                    }
                }
                "IMPP" => {
                    for f in card.ims() {
                        Self::add_row(s, &f.label, &f.value, None);
                    }
                }
                k => {
                    for f in card.fields(k) {
                        Self::add_row(s, &f.label, &f.value, None);
                    }
                }
            }
            if new && s.kind == "EMAIL" && s.rows.borrow().is_empty() {
                Self::add_row(s, contact::labels(s.kind).first().copied().unwrap_or("other"), "", None);
            }
        }
        self.birthday_row.set_visible(!card.birthday().is_empty());
        self.notes.set_visible(!card.text("NOTE").is_empty());
        self.birthday.set_text(&card.birthday());
        self.note.buffer().set_text(&card.text("NOTE"));
    }

    pub fn display_name(&self) -> String {
        self.parts.iter().chain([&self.company, &self.nickname]).map(|e| e.text().to_string())
            .find(|s| !s.trim().is_empty()).unwrap_or_else(|| "this contact".into())
    }

    /// Preserve even incomplete fields that cannot yet be serialized as a card.
    pub fn snapshot(&self) -> Vec<String> {
        let mut fields: Vec<_> = self.parts.iter().chain([&self.nickname, &self.maiden, &self.phonetic_first,
            &self.phonetic_last, &self.company, &self.department, &self.job, &self.birthday])
            .map(|e| e.text().to_string()).collect();
        fields.push(self.company_card.is_active().to_string());
        let note = self.note.buffer();
        fields.push(note.text(&note.start_iter(), &note.end_iter(), true).to_string());
        fields.push(self.photo_data.borrow().as_ref().map(|(bytes, kind)| {
            format!("{kind}:{:?}", glib::compute_checksum_for_data(glib::ChecksumType::Sha256, bytes))
        }).unwrap_or_default());
        for section in &self.sections {
            let rows = section.rows.borrow();
            fields.push(rows.len().to_string());
            for row in rows.iter() {
                fields.push(row.label.dd.selected().to_string());
                fields.push(row.label.own.text().to_string());
                fields.extend(std::iter::once(&row.value).chain(&row.more).map(|e| e.text().to_string()));
            }
        }
        fields
    }

    /// Update only editable properties, preserving the rest of the vCard.
    pub fn store(&self, card: &mut Card) -> Result<(), String> {
        let parts: [String; 5] = std::array::from_fn(|i| self.parts[i].text().trim().to_string());
        let company = self.company.text().trim().to_string();
        if parts.iter().all(|p| p.is_empty()) && company.is_empty() {
            return Err("give it a name or a company".into());
        }
        let is_company = self.company_card.is_active() && !company.is_empty();
        Self::store_name(card, &parts, &company, self.department.text().trim(), is_company);
        card.set_text("TITLE", self.job.text().trim());
        card.set_text("NICKNAME", self.nickname.text().trim());
        card.set_text("X-MAIDENNAME", self.maiden.text().trim());
        card.set_text("X-PHONETIC-FIRST-NAME", self.phonetic_first.text().trim());
        card.set_text("X-PHONETIC-LAST-NAME", self.phonetic_last.text().trim());
        for s in &self.sections {
            let rows = s.rows.borrow();
            match s.kind {
                "ADR" => {
                    let list: Vec<Address> = rows
                        .iter()
                        .map(|r| {
                            let t = |i: usize| r.more.get(i).map(|e| e.text().trim().to_string()).unwrap_or_default();
                            let old = r.old.clone().unwrap_or_default();
                            Address {
                                label: r.label.label(),
                                street: r.value.text().split(" / ").map(str::trim).collect::<Vec<_>>().join("\n"),
                                city: t(0),
                                region: t(1),
                                code: t(2),
                                country: t(3),
                                pobox: old.pobox,
                                ext: old.ext,
                            }
                        })
                        .collect();
                    card.set_postal(&list);
                }
                k => {
                    let list: Vec<Field> = rows.iter().map(|r| Field { label: r.label.label(), value: r.value.text().trim().to_string() }).collect();
                    if k == "EMAIL"
                        && let Some(bad) = list.iter().find(|f| !f.value.is_empty() && !f.value.contains('@'))
                    {
                        return Err(format!("{}: not an email address", bad.value));
                    }
                    if k == "X-ABDATE"
                        && let Some(bad) = list.iter().find(|f| !f.value.is_empty() && contact::parse_date(&f.value).is_none())
                    {
                        return Err(format!("{}: use a date like 2010-06-12", bad.value));
                    }
                    if k == "IMPP" { card.set_ims(&list) } else { card.set_fields(k, &list) }
                }
            }
        }
        card.set_birthday(&self.birthday.text())?;
        let b = self.note.buffer();
        card.set_text("NOTE", b.text(&b.start_iter(), &b.end_iter(), false).trim());
        let photo = self.photo_data.borrow().clone();
        if card.photo() != photo {
            card.set_photo(photo.as_ref().map(|(b, m)| (b.as_slice(), m.as_str())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_edits_preserve_a_custom_formatted_name() {
        let mut card = Card::new("uid", "Alice Doe");
        let mut parts = ["", "Alice", "", "Doe", ""].map(str::to_string);
        card.set_name_parts(&parts);
        card.set_text("FN", "Doe, Alice");
        ContactForm::store_name(&mut card, &parts, "Example", "Sales", false);
        assert_eq!(card.text("FN"), "Doe, Alice");

        parts[1] = "Alex".into();
        ContactForm::store_name(&mut card, &parts, "Example", "Sales", false);
        assert_eq!(card.text("FN"), "Alex Doe");
    }
}
