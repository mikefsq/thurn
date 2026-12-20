use super::*;
use std::collections::{HashMap, HashSet};

pub(super) fn member_label(card: &Card) -> String {
    let name = card.name().replace(['\r', '\n'], " ");
    match card.emails().first() {
        Some((_, email)) if !email.is_empty() => Addr { name: Some(name), email: email.clone() }.to_string(),
        _ => name,
    }
}

#[derive(Default)]
pub(super) struct MemberIndex {
    // An ambiguous name or shared address must not silently pick the first card.
    keys: HashMap<String, Option<usize>>,
    people: Vec<(String, String)>,
    missing: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Review {
    ids: Vec<String>,
    matched: Vec<String>,
    duplicates: usize,
    unresolved: Vec<String>,
    missing: usize,
}

impl Review {
    pub(super) fn validated(self) -> Result<Vec<String>, String> {
        if let Some(first) = self.unresolved.first() {
            return Err(format!("Check “{first}”. Use a unique name or email from this address book."));
        }
        Ok(self.ids)
    }
}

impl MemberIndex {
    pub(super) fn new(book: i64, entries: &[Entry], original: &[String]) -> Self {
        let mut me = Self { missing: original.iter().cloned().collect(), ..Self::default() };
        for e in entries.iter().filter(|e| e.book == book && !e.card.is_group()) {
            let uid = e.card.uid();
            if uid.is_empty() { continue; }
            me.missing.remove(&uid);
            let i = me.people.len();
            let label = member_label(&e.card);
            for key in e.card.emails().into_iter().map(|(_, email)| email).chain([e.card.name(), label.clone()]) {
                if key.trim().is_empty() { continue; }
                let entry = me.keys.entry(key.trim().to_lowercase()).or_insert(Some(i));
                if *entry != Some(i) { *entry = None; }
            }
            me.people.push((uid, label));
        }
        me
    }

    fn matches(&self, token: &str) -> Vec<String> {
        let q = token.to_lowercase();
        if q.chars().count() < 2 { return vec![]; }
        self.people.iter().filter(|(_, label)| label.to_lowercase().contains(&q))
            .take(8).map(|(_, label)| label.clone()).collect()
    }

    pub(super) fn review(&self, text: &str) -> Review {
        let mut result = Review::default();
        let mut seen = HashSet::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let key = line.to_lowercase();
            let item = self.keys.get(&key).copied().unwrap_or_else(|| {
                let parsed = thurn_core::compose::parse_addrs(line);
                let [addr] = parsed.as_slice() else { return None };
                *self.keys.get(&addr.email.to_lowercase())?
            });
            let (uid, name) = if self.missing.contains(line) {
                (line, None)
            } else if let Some(i) = item {
                let (uid, label) = &self.people[i];
                (uid.as_str(), Some(label))
            } else {
                result.unresolved.push(line.to_string());
                continue;
            };
            if seen.insert(uid.to_owned()) {
                result.ids.push(uid.to_string());
                if let Some(label) = name { result.matched.push(label.clone()); }
                else { result.missing += 1; }
            } else { result.duplicates += 1; }
        }
        result
    }
}

#[derive(Default)]
pub(super) struct Recipients {
    pub addresses: Vec<Addr>,
    missing: usize,
    duplicates: usize,
    lists: Vec<String>,
}

fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

impl AddressBook {
    pub(super) fn wire_members(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.completion.attach_members(&self.member_input, move |q| {
            w.upgrade().map(|me| me.member_index.borrow().matches(q)).unwrap_or_default()
        });
        let w = Rc::downgrade(self);
        self.member_input.connect_activate(move |e| {
            let Some(me) = w.upgrade() else { return };
            let text = e.text();
            if text.trim().is_empty() { return; }
            let buf = me.members.buffer();
            let mut end = buf.end_iter();
            if !end.starts_line() { buf.insert(&mut end, "\n"); }
            buf.insert(&mut end, text.trim());
            e.set_text("");
            me.members.scroll_to_iter(&mut end, 0., false, 0., 0.);
        });
        let w = Rc::downgrade(self);
        self.members.buffer().connect_changed(move |_| {
            if let Some(me) = w.upgrade() { me.member_feedback(); }
        });
        let w = Rc::downgrade(self);
        self.member_input.connect_changed(move |_| {
            if let Some(me) = w.upgrade() { me.member_feedback(); }
        });
        let w = Rc::downgrade(self);
        self.destination.connect_selected_notify(move |_| {
            if let Some(me) = w.upgrade() { me.refresh_members(); }
        });
    }

    pub(super) fn refresh_members(&self) {
        let editing = self.editing.borrow();
        let (id, original) = match &*editing {
            Editing::New(_, c) if c.is_group() => (self.destination_id(), vec![]),
            Editing::Old(e) if e.card.is_group() => (Some(e.book), e.card.members()),
            _ => { self.member_index.take(); return; }
        };
        self.member_index.replace(id.map(|id| MemberIndex::new(id, &self.entries.borrow(), &original)).unwrap_or_default());
        self.member_feedback();
    }

    pub(super) fn review_members(&self) -> Review {
        self.member_index.borrow().review(&format!("{}\n{}", text_of(&self.members), self.member_input.text()))
    }

    fn member_feedback(&self) {
        if !self.group_box.get_visible() { return; }
        let report = self.review_members();
        let mut text = format!("{} matched", report.matched.len());
        if report.duplicates > 0 { text += &format!(" · {} skipped", counted(report.duplicates, "duplicate")); }
        if report.missing > 0 { text += &format!(" · {} kept by ID", counted(report.missing, "unavailable member")); }
        if !report.unresolved.is_empty() {
            text += &format!("\nCheck {} · {}", counted(report.unresolved.len(), "unmatched or ambiguous member"), report.unresolved.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
        }
        if !report.matched.is_empty() {
            text += &format!("\n{}", report.matched.iter().take(3).cloned().collect::<Vec<_>>().join(" · "));
            if report.matched.len() > 3 { text += " …"; }
        }
        self.member_status.set_text(&text);
    }

    pub(super) fn recipients(&self, items: &[Item]) -> Recipients {
        let mut out = Recipients::default();
        let mut seen = HashSet::new();
        let entries = self.entries.borrow();
        let collected = self.collected.borrow();
        let mut directory = None;
        let mut add = |a: Option<Addr>| {
            let Some(a) = a.filter(|a| !a.email.trim().is_empty()) else { out.missing += 1; return };
            if seen.insert(a.email.trim().to_lowercase()) { out.addresses.push(a); }
            else { out.duplicates += 1; }
        };
        let primary = |e: &Entry| Some(Addr { name: Some(e.card.name()), email: e.card.emails().first()?.1.clone() });
        for item in items {
            match *item {
                Item::Collected(i) => add(collected.get(i).map(Contact::addr)),
                Item::Card(i) => {
                    let Some(e) = entries.get(i) else { continue };
                    if !e.card.is_group() { add(primary(e)); continue; }
                    out.lists.push(e.card.name());
                    let by_uid = directory.get_or_insert_with(|| entries.iter().filter(|e| !e.card.is_group())
                        .map(|e| ((e.book, e.card.uid()), e)).collect::<HashMap<_, _>>());
                    for uid in e.card.members() { add(by_uid.get(&(e.book, uid)).and_then(|entry| primary(entry))); }
                }
            }
        }
        out
    }

    pub(super) fn update_actions(&self, items: &[Item]) {
        let collected = !items.is_empty() && items.iter().all(|i| matches!(i, Item::Collected(_)));
        self.delete.set_label(if collected { "Remove…" } else { "Delete" });
        self.delete.set_sensitive(collected || items.len() == 1);
        let recipients = self.recipients(items);
        if items.len() > 1 {
            self.title.set_text(&format!("{} selected · {}", items.len(), counted(recipients.addresses.len(), "recipient")));
            self.title.set_visible(true);
            self.empty_new.set_visible(false);
            self.hint.set_text(if recipients.addresses.is_empty() { "No email addresses in this selection." }
                else { "Choose Write to review the recipients." });
        }
        self.write.set_visible(!items.is_empty());
        self.write.set_sensitive(!recipients.addresses.is_empty());
        self.write.set_tooltip_text(Some(if recipients.addresses.is_empty() {
            "Select contacts with email addresses"
        } else { "Compose a message to the selected contacts" }));
    }

    pub(super) fn write_to(self: &Rc<Self>) {
        let Some(gui) = self.gui() else { return };
        let items = self.selected_items();
        let recipients = self.recipients(&items);
        if recipients.addresses.is_empty() { return; }
        if self.dirty() { return self.status.set_text("Save or revert your changes before writing."); }
        if items.len() == 1 && recipients.lists.is_empty() { return gui.compose_to(recipients.addresses); }
        let mut detail = format!("{} selected · Addresses will be visible to everyone in To.", items.len());
        if !recipients.lists.is_empty() { detail += &format!("\nLists · {}", recipients.lists.join(", ")); }
        if recipients.missing > 0 { detail += &format!("\nMissing contact or email address · {} skipped", recipients.missing); }
        if recipients.duplicates > 0 { detail += &format!("\nDuplicate addresses skipped · {}", recipients.duplicates); }
        for address in recipients.addresses.iter().take(6) { detail += &format!("\n{address}"); }
        if recipients.addresses.len() > 6 { detail += &format!("\n… and {} more", recipients.addresses.len()-6); }
        let dialog = gtk::AlertDialog::builder().message(format!("Write to {}?", counted(recipients.addresses.len(), "recipient")))
            .detail(detail).buttons(["Cancel", "Compose"]).cancel_button(0).default_button(1).build();
        let weak = self.gui.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
            if let (Ok(1), Some(g)) = (answer, weak.upgrade()) { g.compose_to(recipients.addresses); }
        });
    }
}

#[test]
fn list_members_match_only_in_the_destination_and_reject_ambiguity() {
    let entries: Vec<_> = [(1,"a","alice"),(1,"b","bob"),(2,"x","alice")].into_iter().enumerate()
        .map(|(i,(book, uid, address))| {
            let mut card = Card::new(uid, "Shared Name");
            card.set_list("EMAIL", &[(vec![], format!("{address}@example.org"))]);
            Entry { id:i as i64, book, card, etag:String::new(), url:String::new() }
        }).collect();
    let index = MemberIndex::new(1, &entries, &[]);
    let review = index.review("Alice@example.org\nShared Name <alice@example.org>\nShared Name\nunknown\nbob@example.org");
    assert_eq!((review.duplicates, review.unresolved.len()), (1,2));
    assert_eq!(review.ids, ["a","b"]);
    assert!(review.validated().is_err());
    assert_eq!(MemberIndex::new(2, &entries, &[]).review("shared name").validated().unwrap(), ["x"]);
}
