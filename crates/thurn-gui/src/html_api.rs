use gtk::prelude::*;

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

#[cfg(not(target_os = "macos"))]
pub fn scroll_js(n: f64) -> String {
    let n = if n.is_finite() { n } else { 0. };
    format!(
        "(function(){{var l=parseFloat(getComputedStyle(document.body).lineHeight);if(!l)l=parseFloat(getComputedStyle(document.body).fontSize)*1.3||20;window.scrollBy(0,{n}*l);}})()"
    )
}

#[cfg(not(target_os = "macos"))]
#[test]
fn scroll_js_preserves_direction_and_rejects_nonfinite_lines() {
    assert_eq!(scroll_js(f64::NAN), scroll_js(0.));
    assert_eq!(scroll_js(f64::INFINITY), scroll_js(0.));
    assert!(scroll_js(-2.5).contains("scrollBy(0,-2.5*l)"));
}
