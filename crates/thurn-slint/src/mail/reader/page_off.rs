//! Build without the HTML worker. HTML messages show as text.
use super::pane::{PaintDone, Pane, on};
use std::rc::Rc;
use thurn_app::{config::ReadingWidth, reader::Page};

#[derive(Default)]
pub struct State;

pub fn connect(pane: &Rc<Pane>) {
    on!(pane, on_theme_changed, |p| if let Some(g) = p.gui.upgrade() { p.set_zoom(g.state.borrow().zoom); });
}

impl Pane {
    pub fn paint(&self, _: i64, _: Page, done: PaintDone) { done(false, None); }
    pub fn page_zoom(&self, _: f32) {}
    pub fn page_selection(&self) -> Option<String> { None }
    pub fn release_page(&self) { self.ui.set_page(false); }
    pub fn show_colors(&self) {}
    pub fn set_width(&self, _: ReadingWidth) {}
    pub fn find_page(&self, _: &str) {}
    pub fn find_page_next(&self, _: bool) {}
}
