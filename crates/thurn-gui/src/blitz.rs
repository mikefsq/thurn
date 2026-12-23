//! HTML reader. The sandbox returns pixels, a bounded text fallback,
//! link metadata, interaction results and Clean HTML for the composer.
mod pane;
mod tiles;

use crate::html_api::{HtmlApi, OnHover, OnLink};
use gtk::{gdk, gio, glib, prelude::*};
use pane::Pane;
use std::{process::Child, rc::Rc};
use thurn_blitz::Pipes;
pub(crate) use thurn_blitz::{Input, readable};
use thurn_core::config::ViewPrefs;

/// Worker is this program again. Test binary has no worker, so scripts name a built one.
fn launch() -> anyhow::Result<(Child, Pipes)> {
    #[cfg(not(test))]
    let binary = std::env::current_exe()?;
    #[cfg(test)]
    let binary = std::env::var_os("THURN_TEST_BLITZ_BIN").ok_or_else(|| anyhow::anyhow!("Missing test renderer"))?;
    Pipes::launch(binary.as_ref())
}

pub(crate) async fn clean_quote(source: String) -> Option<String> {
    let page = Input::quote(source);
    if !page.fits() {
        return None;
    }
    let (mut child, mut pipes) = launch().ok()?;
    let work = gio::spawn_blocking(move || pipes.quote(page));
    let result = glib::future_with_timeout(std::time::Duration::from_secs(10), work).await;
    let _ = child.kill();
    let _ = child.wait();
    result.ok()?.ok()?.ok()
}

pub fn worker() -> glib::ExitCode {
    match thurn_blitz::run() {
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
        self.pane.enqueue(thurn_blitz::Event::Next(forward));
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
