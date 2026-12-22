//! HTML reader. The sandbox returns pixels, a bounded text fallback,
//! link metadata, interaction results and Clean HTML for the composer.
mod clean;
mod colors;
pub(crate) use colors::readable;
mod engine;
mod pane;
mod protocol;
mod sandbox;
mod sanitize;
mod tiles;

use crate::html_api::{HtmlApi, OnHover, OnLink};
use gtk::{gdk, glib, prelude::*};
use pane::Pane;
pub(crate) use protocol::Input;
use protocol::Mode;
use std::rc::Rc;
use thurn_core::config::ViewPrefs;

fn line_width_css(width: thurn_core::config::ReadingWidth) -> String {
    width.columns().map_or_else(String::new, |n| {
        // Relative units follow the reader zoom. Keep the left edge aligned with the header.
        format!("body,p,ul,ol{{max-width:{}em}}", n / 2)
    })
}

impl Input {
    pub(crate) fn html(source: String, original: bool, inline: Vec<(String, String, Vec<u8>)>) -> Self {
        let mode = if original { Mode::Original } else { Mode::Clean };
        let images = inline
            .into_iter()
            .filter(|(id, mime, _)| original && !id.is_empty() && mime.starts_with("image/"))
            .map(|(id, _, bytes)| (id.to_ascii_lowercase(), bytes))
            .collect();
        Self { mode, source, alternative: None, css: String::new(), images }
    }

    pub(crate) fn text(bodies: thurn_render::Bodies) -> Self {
        let source = bodies.text.unwrap_or_default();
        // Don't retain an oversized alternative for theme changes.
        let alternative =
            bodies.html.filter(|html| source.is_empty() || source.len() + html.len() <= protocol::MAX_PAGE);
        Self { mode: Mode::Text, source, alternative, css: String::new(), images: Default::default() }
    }
}

/// Escape literal text before handing it to the HTML layout engine. Link
/// destinations still pass through the reader's inspection popover.
fn literal(text: &str) -> String {
    use thurn_render::{browser::escape, links::find_in_text};
    let mut out = String::new();
    let mut start = 0;
    for (a, b) in find_in_text(text) {
        out.push_str(&escape(&text[start..a]));
        let url = escape(&text[a..b]);
        let scheme = if url.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("www.")) { "http://" } else { "" };
        out.push_str(&format!(r#"<a href="{scheme}{url}">{url}</a>"#));
        start = b;
    }
    out.push_str(&escape(&text[start..]));
    out
}

pub(crate) async fn clean_quote(source: String) -> Option<String> {
    protocol::Pipes::quote(source).await
}

pub fn worker() -> glib::ExitCode {
    match engine::run() {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(_) => glib::ExitCode::FAILURE,
    }
}

pub struct Reader {
    pub widget: gtk::Box,
    pane: Rc<Pane>,
}

impl Reader {
    pub fn new(link: OnLink, hover: OnHover) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        let pane = Pane::new(link, hover);
        widget.append(&pane.scroll);
        let command = |action| {
            let weak = Rc::downgrade(&pane);
            move || {
                if let Some(p) = weak.upgrade() {
                    p.edit(action);
                }
            }
        };
        crate::preview::reader_actions(&widget, command("clipboard.copy"), command("selection.select-all"));
        Self { widget, pane }
    }

    pub fn prepare_blitz(
        &self,
        message: i64,
        input: Input,
        bg: gdk::RGBA,
        done: impl FnOnce(bool, Option<thurn_render::Rendered>) -> bool + 'static,
    ) {
        self.pane.prepare(message, input, bg, Box::new(done));
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn frame_ready(&self) -> bool { self.pane.frame_ready() }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn worker_pid(&self) -> u32 { self.pane.worker_pid() }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn kill_worker(&self) { self.pane.kill_worker(); }

    pub fn configure(&self, prefs: &ViewPrefs) {
        self.pane.set_width(prefs.reading_width);
        self.pane.scroll.set_kinetic_scrolling(prefs.smooth_scrolling);
        self.pane.wheel.set(prefs.message_scroll_lines.unwrap_or_default());
    }
}

impl HtmlApi for Reader {
    fn release(&self) {
        self.pane.release();
    }
    fn set_zoom(&self, z: f64) {
        self.pane.zoom.set(z as f32);
        self.pane.draw();
    }
    fn refresh_theme(&self, bg: gdk::RGBA) {
        self.pane.refresh_theme(bg);
    }
    fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static) {
        done(self.pane.selection.borrow().clone());
    }
    fn find(&self, text: &str, done: impl Fn(u32) + 'static) {
        self.pane.find(text, Box::new(done));
    }
    fn find_again(&self, forward: bool) {
        self.pane.enqueue(protocol::Event::Next(forward));
    }
    fn edit(&self, action: &str) -> bool {
        self.pane.scroll.has_focus() && self.pane.edit(action)
    }
    fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered) {
        self.pane.bind_colors(&p.colors);
        let button = p.colors.button.downgrade();
        let fallback = crate::html_api::show_text(p, body);
        self.pane.fallback.replace(Some(Box::new(move || {
            if let Some(btn) = button.upgrade() {
                btn.set_visible(false);
            }
            fallback();
        })));
    }
    #[cfg(feature = "dev-shots")]
    fn scroll_lines(&self, n: f64) {
        self.pane.scroll_by(n * 20.);
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "macos", feature = "macos-gui"))]
pub(crate) use tests::run_live_reader_switch;
