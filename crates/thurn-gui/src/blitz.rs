//! Linux HTML reader. The sandbox returns pixels, a bounded text fallback,
//! link metadata and interaction results. Only this path accepts unfiltered HTML.
mod clean;
mod colors;
mod engine;
mod pane;
mod protocol;
mod sanitize;
mod tiles;

use crate::html_api::{HtmlApi, OnHover, OnLink};
use gtk::{gdk, glib, prelude::*};
use pane::Pane;
pub(crate) use protocol::Input;
use protocol::Mode;
use std::{cell::Cell, rc::Rc};
use thurn_core::config::{HtmlRenderer, ViewPrefs};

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

pub fn worker() -> glib::ExitCode {
    match engine::run() {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(_) => glib::ExitCode::FAILURE,
    }
}

pub fn enabled(prefs: &ViewPrefs) -> bool {
    !cfg!(has_webkit) || prefs.html_renderer == HtmlRenderer::Blitz
}

pub struct Reader {
    pub widget: gtk::Box,
    pane: Rc<Pane>,
    zoom: Cell<f64>,
    #[cfg(has_webkit)]
    system: std::cell::OnceCell<crate::htmlview::HtmlView>,
    active: Cell<bool>,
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
        Self {
            widget,
            pane,
            zoom: Cell::new(1.0),
            active: Cell::new(true),
            #[cfg(has_webkit)]
            system: Default::default(),
        }
    }

    pub fn prepare_blitz(
        &self,
        message: i64,
        input: Input,
        bg: gdk::RGBA,
        done: impl FnOnce(bool, Option<thurn_render::Rendered>) -> bool + 'static,
    ) {
        if self.active.get() {
            self.pane.prepare(message, input, bg, Box::new(done));
        } else {
            done(false, None);
        }
    }

    pub fn configure(&self, prefs: &ViewPrefs) -> bool {
        self.pane.scroll.set_kinetic_scrolling(prefs.smooth_scrolling);
        self.pane.wheel.set(prefs.message_scroll_lines.unwrap_or_default());
        let active = enabled(prefs);
        if self.active.get() == active {
            return false;
        }
        self.release();
        self.active.set(active);
        if active && self.pane.scroll.parent().is_none() {
            self.widget.append(&self.pane.scroll);
        }
        self.pane.scroll.set_visible(active);
        #[cfg(has_webkit)]
        {
            if !active {
                let system = self.system.get_or_init(|| {
                    let h = crate::htmlview::HtmlView::new(self.pane.link.clone(), self.pane.hover.clone());
                    if crate::html_enabled() {
                        self.widget.append(&h.widget);
                    } else {
                        self.widget.remove(&self.pane.scroll);
                    }
                    h
                });
                system.set_zoom(self.zoom.get());
            }
            if let Some(h) = self.system.get() {
                h.widget.set_visible(!active);
            }
        }
        true
    }

    #[cfg(all(has_webkit, test))]
    pub fn view(&self) -> webkit6::WebView {
        self.system.get().unwrap().view()
    }

    #[cfg(all(has_webkit, any(test, feature = "graph-fixture")))]
    pub fn fail_test_load(&self) {
        self.system.get().unwrap().fail_test_load();
    }
}

macro_rules! system {
    ($self:ident,$method:ident($($arg:expr),*))=>{
        #[cfg(has_webkit)]
        if !$self.active.get() {
            return $self.system.get().unwrap().$method($($arg),*);
        }
    }
}

impl HtmlApi for Reader {
    fn prepare(&self, page: &str, bg: Option<gdk::RGBA>, done: impl FnOnce(bool) -> bool + 'static) {
        system!(self, prepare(page, bg, done));
        // A system-renderer request that lost a race with a renderer change.
        #[cfg(not(has_webkit))]
        let _ = (page, bg);
        done(false);
    }
    fn release(&self) {
        system!(self, release());
        self.pane.release();
    }
    fn set_zoom(&self, z: f64) {
        self.zoom.set(z);
        self.pane.zoom.set(z as f32);
        system!(self, set_zoom(z));
        self.pane.draw();
    }
    fn refresh_theme(&self, bg: gdk::RGBA) {
        system!(self, refresh_theme(bg));
        self.pane.refresh_theme(bg);
    }
    fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static) {
        system!(self, selected_text(done));
        done(self.pane.selection.borrow().clone());
    }
    fn find(&self, text: &str, done: impl Fn(u32) + 'static) {
        system!(self, find(text, done));
        self.pane.find(text, Box::new(done));
    }
    fn find_again(&self, forward: bool) {
        system!(self, find_again(forward));
        self.pane.enqueue(protocol::Event::Next(forward));
    }
    fn edit(&self, action: &str) -> bool {
        system!(self, edit(action));
        self.pane.scroll.has_focus() && self.pane.edit(action)
    }
    fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered) {
        system!(self, fallback(p, body));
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
        system!(self, scroll_lines(n));
        self.pane.scroll_by(n * 20.);
    }
}

#[cfg(test)]
mod tests;
