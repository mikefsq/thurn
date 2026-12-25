//! Search field, order, filters and the name of a saved view.
use super::*;
use thurn_app::tasks::search::term;

const FIELDS: [&str; 9] = ["is", "has", "tag", "list", "project", "priority", "due", "planned", "person"];

impl TaskWindow {
    pub(super) fn connect_search(self: &Rc<Self>) {
        let ui = self.window.global::<TaskSearch>();
        ui.on_edited(self.on(|w| w.draw_changed()));
        ui.on_sorted(self.on(|w| w.draw_changed()));
        ui.on_save_view(self.on(|w| w.save_view()));
        let weak = Rc::downgrade(self);
        ui.on_add_filter(move |field, value, exclude| {
            let (Some(w), Some(field)) = (weak.upgrade(), FIELDS.get(field as usize)) else { return };
            let value = value.trim();
            if value.is_empty() { return; }
            let minus = if exclude { "-" } else { "" };
            w.set_search(format!("{} {minus}{}", w.search_text().trim(), term(field, value)).trim());
        });
    }

    fn draw_changed(self: &Rc<Self>) {
        let now = (self.search_text(), self.sort());
        if *self.positions.drawn.borrow() != now { self.draw(); }
    }

    pub(super) fn search_text(&self) -> String { self.window.global::<TaskSearch>().get_text().into() }

    /// Draws soon, unless the caller draws first.
    pub(super) fn set_search(self: &Rc<Self>, text: &str) {
        self.window.global::<TaskSearch>().set_text(text.into());
        self.draw_soon();
    }

    pub(super) fn sort(&self) -> usize { self.window.global::<TaskSearch>().get_sort().max(0) as usize }

    pub(super) fn set_sort(self: &Rc<Self>, sort: usize) {
        self.window.global::<TaskSearch>().set_sort(sort as i32);
        self.draw_soon();
    }

    fn draw_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        thurn_app::runtime::spawn(async move { if let Some(w) = weak.upgrade() { w.draw_changed(); } });
    }

    pub(super) fn rename_view(self: &Rc<Self>, i: usize) {
        let (Some(g), Some(saved)) = (self.gui.upgrade(), self.prefs.borrow().saved.get(i).cloned()) else { return };
        let weak = Rc::downgrade(self);
        let name = saved.name.clone();
        g.ask_text(self.frame.borrow().as_ref(), "Rename Saved View", "Name", &name, "Rename", move |name| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut p = w.prefs.borrow_mut();
                if p.saved.get(i) != Some(&saved) { return; }
                p.saved[i].name = name;
            }
            w.navigation();
            w.persist();
        });
    }
}
