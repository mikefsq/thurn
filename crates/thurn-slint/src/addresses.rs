//! Address suggestions behind ui/common/address-field.slint.
use crate::Gui;
use slint::{ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};

/// Names for the text typed so far, instead of the address book.
pub type Members = Box<dyn Fn(&str) -> Vec<String>>;

pub struct Completion {
    gui: Weak<Gui>,
    generation: Cell<u64>,
    /// What each shown suggestion inserts.
    inserts: RefCell<Vec<String>>,
    members: Option<Members>,
}

fn token(text: &str) -> &str { text.rsplit(',').next().unwrap_or("").trim() }

pub fn strings(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(items.into_iter().map(SharedString::from)))
}

impl Completion {
    pub fn new(gui: &Gui, members: Option<Members>) -> Rc<Self> {
        Rc::new(Self { gui: gui.weak(), generation: Cell::default(), inserts: RefCell::default(), members })
    }

    pub fn hide(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.inserts.take();
    }

    /// `show` gets labels and notes, only while `text` is still the newest.
    pub fn find(self: &Rc<Self>, text: &str, show: impl Fn(Vec<String>, Vec<String>) + 'static) {
        self.hide();
        show(vec![], vec![]);
        if let Some(members) = &self.members {
            let query = text.trim();
            if !query.contains('<') {
                self.present(query, members(query).into_iter().map(|m| (m.clone(), String::new(), m.clone(), m)).collect(), &show);
            }
            return;
        }
        let query = token(text).to_owned();
        if query.contains('<') || query.chars().count() < 2 { return; }
        let Some(book) = self.gui.upgrade().map(|g| g.contacts.clone()) else { return };
        let (me, generation, asked) = (Rc::downgrade(self), self.generation.get(), query.clone());
        thurn_app::runtime::spawn(async move {
            let result = thurn_app::jobs::work("complete", move || book.query(&asked, 8)).await;
            let Some(me) = me.upgrade().filter(|me| me.generation.get() == generation) else { return };
            let found = match result {
                Ok(Ok(contacts)) => contacts.into_iter().map(|c| {
                    let note = if c.in_book && c.sent == 0 { "address book".to_owned() } else { format!("you wrote {}×", c.sent) };
                    (c.label(), note, c.insert_text(), c.email)
                }).collect(),
                Ok(Err(e)) => { log::warn!("address completion: {e:#}"); vec![] }
                Err(_) => vec![],
            };
            me.present(&query, found, &show);
        });
    }

    fn present(&self, query: &str, found: Vec<(String, String, String, String)>, show: &impl Fn(Vec<String>, Vec<String>)) {
        if found.is_empty() || (found.len() == 1 && found[0].3.eq_ignore_ascii_case(query)) { return; }
        let (mut labels, mut notes, mut inserts) = (vec![], vec![], vec![]);
        for (label, note, insert, _) in found {
            labels.push(label);
            notes.push(note);
            inserts.push(insert);
        }
        self.inserts.replace(inserts);
        show(labels, notes);
    }

    /// Only the part after the last comma changes.
    pub fn complete(&self, text: &str, index: usize) -> String {
        let inserts = self.inserts.borrow();
        let Some(insert) = inserts.get(index) else { return text.to_owned() };
        if self.members.is_some() { return insert.clone(); }
        let keep = text.rfind(',').map_or(String::new(), |at| format!("{}, ", text[..at].trim_end()));
        format!("{keep}{insert}, ")
    }
}

/// `addresses!(crate::ui::compose, gui, &window);` or with a `Members` source as fourth argument.
/// The area's .slint file must export Addresses.
#[macro_export]
macro_rules! addresses {
    ($area:path, $gui:expr, $window:expr) => { $crate::addresses!(@ $area, $gui, $window, None) };
    ($area:path, $gui:expr, $window:expr, $members:expr) => { $crate::addresses!(@ $area, $gui, $window, Some($members)) };
    (@ $area:path, $gui:expr, $window:expr, $members:expr) => {{
        use {slint::ComponentHandle as _, $area as area, $crate::addresses::{Completion, strings}};
        let completion = Completion::new($gui, $members);
        let global = $window.global::<area::Addresses>();
        let (c, w) = (completion.clone(), $window.as_weak());
        global.on_find(move |text| {
            let w = w.clone();
            c.find(&text, move |labels, notes| if let Some(w) = w.upgrade() {
                let global = w.global::<area::Addresses>();
                global.set_notes(strings(notes));
                global.set_labels(strings(labels));
            });
        });
        let (c, w) = (completion.clone(), $window.as_weak());
        global.on_hide(move || {
            c.hide();
            if let Some(w) = w.upgrade() { w.global::<area::Addresses>().set_labels(strings([])); }
        });
        global.on_complete(move |text, i| completion.complete(&text, i as usize).into());
    }};
}

#[test]
fn only_the_last_address_is_replaced() {
    let c = Completion { gui: Weak::new(), generation: Cell::default(), inserts: RefCell::default(), members: None };
    c.inserts.replace(vec!["Bob <bob@example.org>".into()]);
    assert_eq!(c.complete("a@example.org , bo", 0), "a@example.org, Bob <bob@example.org>, ");
    assert_eq!(c.complete("bo", 0), "Bob <bob@example.org>, ");
    assert_eq!(c.complete("bo", 1), "bo");
}
