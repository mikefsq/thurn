use gtk::prelude::*;
use gtk::gdk;
use std::rc::Rc;

#[cfg(has_blitz)]
pub(crate) use crate::blitz::Reader;
#[cfg(not(has_blitz))]
pub(crate) use crate::htmlview::HtmlView as Reader;

/// Destination, visible label and click coordinates.
pub type OnLink = Rc<dyn Fn(&str, &str, f64, f64)>;
pub type OnHover = Rc<dyn Fn(Option<&str>, &str)>;

pub(crate) trait HtmlApi {
    fn prepare(&self, page: &str, bg: Option<gdk::RGBA>, done: impl FnOnce(bool) -> bool + 'static);
    fn refresh_theme(&self, bg: gdk::RGBA);
    fn set_zoom(&self, z: f64);
    fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static);
    fn find(&self, text: &str, done: impl Fn(u32) + 'static);
    fn find_again(&self, forward: bool);
    fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered);
    fn available(&self) -> bool { true }
    fn begin_loading(&self) -> bool { false }
    fn release(&self) {}
    fn edit(&self, _action: &str) -> bool { false }
    #[cfg(any(feature = "dev-shots", all(test, windows)))]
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

#[cfg(any(has_webkit, all(windows, any(test, feature = "dev-shots"))))]
pub fn scroll_js(n: f64) -> String {
    let n = if n.is_finite() { n } else { 0. };
    format!(
        "(function(){{var l=parseFloat(getComputedStyle(document.body).lineHeight);if(!l)l=parseFloat(getComputedStyle(document.body).fontSize)*1.3||20;window.scrollBy(0,{n}*l);}})()"
    )
}

#[cfg(any(has_webkit, windows))]
#[test]
fn scroll_js_preserves_direction_and_rejects_nonfinite_lines() {
    assert_eq!(scroll_js(f64::NAN), scroll_js(0.));
    assert_eq!(scroll_js(f64::INFINITY), scroll_js(0.));
    assert!(scroll_js(-2.5).contains("scrollBy(0,-2.5*l)"));
}
