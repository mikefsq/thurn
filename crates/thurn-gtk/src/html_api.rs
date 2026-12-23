use gtk::prelude::*;
use gtk::gdk;
use std::rc::Rc;

pub(crate) use crate::blitz::Reader;

/// Destination, visible label and click coordinates.
pub type OnLink = Rc<dyn Fn(&str, &str, f64, f64)>;
pub type OnHover = Rc<dyn Fn(Option<&str>, &str)>;

pub(crate) trait HtmlApi {
    fn refresh_theme(&self, bg: gdk::RGBA);
    fn set_zoom(&self, z: f64);
    fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static);
    fn find(&self, text: &str, done: impl Fn(u32) + 'static);
    fn find_again(&self, forward: bool);
    fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered);
    fn release(&self);
    fn edit(&self, action: &str) -> bool;
    #[cfg(feature = "dev-shots")]
    fn scroll_lines(&self, n: f64);
    #[cfg(feature = "dev-shots")]
    fn snapshot(&self, _window: &impl IsA<gtk::Widget>, snap: gtk::Snapshot,
        done: impl FnOnce(gtk::Snapshot) + 'static) { done(snap); }
}

pub fn show_text(p: &crate::preview::Preview, body: &thurn_render::Rendered) -> Box<dyn FnOnce()> {
    let (stack, text) = (p.stack.downgrade(), p.text.downgrade());
    let plain = body.plain_text();
    Box::new(move || {
        if let (Some(stack), Some(text)) = (stack.upgrade(), text.upgrade())
            && stack.visible_child_name().as_deref() == Some("html")
        {
            text.buffer().set_text(&plain);
            stack.set_visible_child_name("text");
        }
    })
}
