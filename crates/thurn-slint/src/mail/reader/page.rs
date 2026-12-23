//! Page painted by the isolated worker: this program again, started with `--blitz-worker`.
//! It sends pixels, a text fallback, links and answers to the mouse.
use super::pane::{Pane, model, on};
use crate::{clipboard::copy_text, ui::mail::Tile};
use futures_util::future::{Either, select};
use std::{cell::{Cell, RefCell}, collections::VecDeque, future::Future, pin::pin, process::Child, rc::Rc, time::{Duration, Instant}};
use thurn_app::{config::ReadingWidth, jobs, reader::Page, runtime};
use thurn_blitz::{Area, Event, Input, Mode, Palette, Pipes, Reply, Tiles, Unit, inspect_links, line_width_css, readable};
use thurn_render::Rendered;

type Done = Box<dyn FnOnce(bool, Option<Rendered>) -> bool>;

struct Session {
    child: Child,
    queue: VecDeque<Event>,
    wake: async_channel::Sender<()>,
    /// Runs with the first frame.
    done: Option<Done>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The supervisor takes its renderer along.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy)]
struct Press { x: f32, y: f32, single: bool, moved: bool }

#[derive(Default)]
pub struct State {
    session: RefCell<Option<Session>>,
    tiles: RefCell<Tiles<slint::Image>>,
    /// Body size and device pixels per pixel.
    size: Cell<(f32, f32, f32)>,
    zoom: Cell<f32>,
    width: Cell<ReadingWidth>,
    selection: RefCell<Option<String>>,
    /// Page in the reading style of Thurn. New colours or widths start it again.
    clean: RefCell<Option<Input>>,
    /// Colours over the sender's own.
    original: Cell<Option<Palette>>,
    sender_colors: Cell<bool>,
    message: Cell<Option<i64>>,
    /// Search text that waits for its count.
    find: RefCell<Option<String>>,
    press: Cell<Option<Press>>,
    /// Time, place and number of the last press.
    clicks: Cell<Option<(Instant, f32, f32, u32)>>,
}

const TIMEOUT: Duration = Duration::from_secs(10);
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

pub fn connect(pane: &Rc<Pane>) {
    on!(pane, on_resized, |p, w, h, scale| { p.page.size.set((w, h, scale)); p.draw() });
    on!(pane, on_scrolled, |p| p.draw());
    on!(pane, on_theme_changed, |p| {
        if let Some(g) = p.gui.upgrade() { p.set_zoom(g.state.borrow().zoom); }
        p.refresh_page()
    });
    on!(pane, on_colors_clicked, |p| p.swap_colors());
    on!(pane, on_pressed, |p, x, y| p.press(x, y));
    on!(pane, on_dragged, |p, x, y| p.drag(x, y));
    on!(pane, on_released, |p, x, y, touch| p.release(x, y, touch));
    on!(pane, on_canceled, |p| p.page.press.set(None));
    // Hover between drag steps would keep the worker from skipping old ones.
    on!(pane, on_hovered, |p, x, y| if p.page.press.get().is_none() { p.enqueue(Event::Hover(x, y)); });
    on!(pane, on_left, |p| p.hover_link(None));
    on!(pane, on_copy, |p| if let Some(text) = p.selected_text() { copy_text(&text); });
    on!(pane, on_select_all, |p| p.enqueue(Event::All));
}

/// The test binary has no worker, so a script names a built program.
fn launch() -> anyhow::Result<(Child, Pipes)> {
    #[cfg(not(test))]
    let binary = std::env::current_exe()?;
    #[cfg(test)]
    let binary = std::path::PathBuf::from(std::env::var_os("THURN_TEST_BLITZ_BIN").ok_or_else(|| anyhow::anyhow!("Missing test renderer"))?);
    Pipes::launch(&binary)
}

/// None after a failure, a panic or the time limit.
async fn limited<T>(work: impl Future<Output = Result<anyhow::Result<T>, String>>) -> Option<T> {
    match select(pin!(work), pin!(runtime::sleep(TIMEOUT))).await {
        Either::Left((Ok(Ok(value)), _)) => Some(value),
        _ => None,
    }
}

impl Pane {
    fn area(&self) -> Area {
        let (w, h, scale) = self.page.size.get();
        let size = |v: f32, initial| if v > 1. { v.ceil() as u32 } else { initial };
        Area {
            width: size(w, 800), height: size(h, 500), scale: (scale.ceil() as u32).clamp(1, 4),
            x: (-self.ui.get_scroll_x()).max(0.) as u32, y: (-self.ui.get_scroll_y()).max(0.) as u32, zoom: self.page.zoom.get(),
        }
    }

    pub fn page_zoom(&self, zoom: f32) {
        self.page.zoom.set(zoom);
        self.draw();
    }

    pub fn page_selection(&self) -> Option<String> { self.page.selection.borrow().clone() }

    fn draw(&self) {
        if let Some(s) = self.page.session.borrow().as_ref() && self.page.tiles.borrow().next(self.area()).is_some() {
            let _ = s.wake.try_send(());
        }
    }

    pub fn enqueue(&self, event: Event) {
        let mut slot = self.page.session.borrow_mut();
        let Some(s) = slot.as_mut() else { return };
        let colors = matches!(event, Event::Colors(_));
        if colors { s.queue.retain(|e| !matches!(e, Event::Colors(_))); }
        // Pointer motion and scroll drags must not fill the pipe.
        if let Some(last) = s.queue.back_mut() && matches!((&*last, &event),
            (Event::Hover(..), Event::Hover(..)) | (Event::Draw, Event::Draw) | (Event::Extend(..), Event::Extend(..)) | (Event::Find(_), Event::Find(_)))
        {
            *last = event;
        } else if s.queue.len() < 32 || colors {
            s.queue.push_back(event);
        }
        let _ = s.wake.try_send(());
    }

    pub fn release_page(&self) {
        let p = &self.page;
        // Outside the borrow: `done` may own things that come back here.
        let old = p.session.take();
        p.clean.take();
        p.find.take();
        p.selection.take();
        p.original.set(None);
        p.message.set(None);
        p.press.set(None);
        p.tiles.take();
        self.ui.set_tiles(model([]));
        self.ui.set_page(false);
        self.ui.set_has_selection(false);
        self.ui.set_has_colors(false);
        self.ui.set_over_link(false);
        drop(old);
    }

    fn palette(&self) -> Palette {
        let rgb = |c: slint::Color| [c.red(), c.green(), c.blue()];
        let bg = rgb(self.ui.get_paper());
        Palette { bg, fg: readable(rgb(self.ui.get_ink()), bg), link: readable(rgb(self.ui.get_link_ink()), bg) }
    }

    pub fn show_colors(&self) {
        self.ui.set_has_colors(self.page.original.get().is_some());
        self.ui.set_sender_colors(self.page.sender_colors.get());
    }

    fn swap_colors(&self) {
        let Some(palette) = self.page.original.get() else { return };
        let sender = !self.page.sender_colors.get();
        self.page.sender_colors.set(sender);
        self.show_colors();
        self.enqueue(Event::Colors((!sender).then_some(palette)));
    }

    /// `done` runs once, with the first frame or after a failure. It returns false when nobody wants the page any more.
    pub fn paint(self: &Rc<Self>, message: i64, page: Page, done: Done) {
        let input = match page {
            Page::Text(bodies) => Input::text(bodies),
            Page::Html { html, original, inline } => Input::html(html, original, inline),
        };
        let p = &self.page;
        if p.message.replace(Some(message)) != Some(message) { p.sender_colors.set(false); }
        let original = input.mode == Mode::Original;
        p.original.set(original.then(|| self.palette()));
        p.clean.replace((!original && input.fits()).then(|| input.clone()));
        p.selection.take();
        p.find.take();
        self.start(input, Some(done));
    }

    pub fn set_width(self: &Rc<Self>, width: ReadingWidth) {
        if self.page.width.replace(width) != width { self.restart(); }
    }

    /// Colours or text size of the window changed.
    fn refresh_page(self: &Rc<Self>) {
        if self.page.original.get().is_none() { return self.restart(); }
        let palette = self.palette();
        if self.page.original.replace(Some(palette)) != Some(palette) && !self.page.sender_colors.get() {
            self.enqueue(Event::Colors(Some(palette)));
        }
    }

    fn restart(self: &Rc<Self>) {
        let Some(input) = self.page.clean.borrow().clone() else { return };
        self.page.selection.take();
        self.ui.set_has_selection(false);
        let done = self.take_done();
        self.start(input, done);
    }

    fn take_done(&self) -> Option<Done> { self.page.session.borrow_mut().as_mut().and_then(|s| s.done.take()) }

    /// The text of the message replaces the page.
    fn fail(&self, body: Option<Rendered>) {
        let done = self.take_done();
        self.release_page();
        log::debug!("Showing text fallback for Blitz");
        if let Some(done) = done { done(false, body); }
    }

    fn css(&self) -> String {
        let hex = |[r, g, b]: [u8; 3]| format!("#{r:02x}{g:02x}{b:02x}");
        let p = self.palette();
        // A macOS point is one pixel, but the page counts 4/3. Keep that larger text there.
        let points = if cfg!(target_os = "macos") { 1. } else { 0.75 };
        format!("html,body{{background:{}}}body{{color:{};font-family:system-ui,sans-serif;font-size:{}pt}}a{{color:{link}}}blockquote{{border-color:{link}}}{}",
            hex(p.bg), hex(p.fg), self.ui.get_base_size() * points, line_width_css(self.page.width.get().columns()), link = hex(p.link))
    }

    fn start(self: &Rc<Self>, mut input: Input, done: Option<Done>) {
        let p = &self.page;
        let old = p.session.take();
        drop(old);
        let started = if input.fits() { launch().ok() } else { None };
        let Some((child, mut pipes)) = started else {
            self.release_page();
            if let Some(done) = done { done(false, None); }
            return;
        };
        if p.original.get().is_none() { input.css = self.css(); }
        let (wake, rx) = async_channel::bounded(1);
        p.session.replace(Some(Session { child, wake, queue: VecDeque::new(), done }));
        let palette = p.original.get().filter(|_| !p.sender_colors.get());
        self.enqueue(palette.map_or(Event::Draw, |p| Event::Colors(Some(p))));
        let weak = Rc::downgrade(self);
        // Dropping the session closes `rx`, and with it this loop.
        runtime::spawn(async move {
            let init = limited(jobs::work("html", move || {
                let (accepted, body) = pipes.initialize(input)?;
                anyhow::Ok((pipes, accepted, body))
            })).await;
            if rx.is_closed() { return; }
            let Some((mut pipes, true, mut body)) = init else {
                if let Some(p) = weak.upgrade() { p.fail(init.and_then(|(.., body)| body)); }
                return;
            };
            let mut initial = true;
            while rx.recv().await.is_ok() {
                loop {
                    if rx.is_closed() { return; }
                    let Some(p) = weak.upgrade() else { return };
                    let mut area = p.area();
                    // Answers to the user go before tiles for later.
                    let queued = p.page.session.borrow_mut().as_mut().and_then(|s| s.queue.pop_front());
                    let event = if let Some(event) = queued {
                        if initial && p.page.session.borrow().as_ref().is_some_and(|s| s.done.is_some()) { (area.x, area.y) = (0, 0); }
                        event
                    } else {
                        let next = p.page.tiles.borrow().next(area);
                        let Some(tile) = next else { break };
                        area = tile;
                        Event::Draw
                    };
                    drop(p);
                    let reset = std::mem::take(&mut initial) || !matches!(event, Event::Draw);
                    let answer = limited(jobs::work("html", move || {
                        let (mut reply, pixels) = pipes.transact(area, &event)?;
                        let links = reply.clean_links.take().map(inspect_links).transpose()?;
                        anyhow::Ok((pipes, event, reply, pixels, links))
                    })).await;
                    if rx.is_closed() { return; }
                    let Some(p) = weak.upgrade() else { return };
                    let Some((next, event, reply, pixels, links)) = answer else { return p.fail(body.take()) };
                    pipes = next;
                    if let Some(done) = p.take_done() {
                        if let (Some(body), Some(links)) = (&mut body, links) { body.links = links; }
                        let wanted = done(true, body.take());
                        if rx.is_closed() { return; }
                        if !wanted {
                            p.page.session.take();
                            return;
                        }
                        p.ui.set_scroll_x(0.);
                        p.ui.set_scroll_y(0.);
                    }
                    p.answer(area, event, reply, &pixels, reset);
                }
            }
        });
    }

    fn answer(&self, area: Area, event: Event, reply: Reply, pixels: &[u8], reset: bool) {
        if reply.unchanged { return; }
        let link = reply.link.filter(|(uri, _)| thurn_render::browser::allowed_link(uri));
        match &event {
            Event::Click(x, y) => {
                if let Some((uri, label)) = link { self.show_link(&uri, &label, *x, *y); }
                return;
            }
            Event::Hover(..) => return self.hover_link(link.as_ref().map(|(uri, label)| (uri.as_str(), label.as_str()))),
            // A newer search is on its way.
            Event::Find(term) if self.page.find.borrow().as_ref() != Some(term) => return,
            _ => {}
        }
        if !matches!(event, Event::Draw) {
            self.ui.set_has_selection(reply.selection.is_some());
            self.page.selection.replace(reply.selection);
        }
        let Ok((w, h)) = area.dimensions() else { return };
        let frame = slint::Image::from_rgb8(slint::SharedPixelBuffer::clone_from_slice(pixels, w, h));
        let extent = (reply.extent.0.max(area.width), reply.extent.1.max(area.height));
        let shown: Vec<_> = {
            let mut tiles = self.page.tiles.borrow_mut();
            tiles.fixed = reply.fixed;
            tiles.put(area, frame, extent, reset || reply.fixed, self.area());
            tiles.frames.iter().map(|(a, image)| Tile {
                x: a.x as f32, y: a.y as f32, width: a.width as f32, height: a.height as f32, image: image.clone(),
            }).collect()
        };
        self.ui.set_page_width(extent.0 as f32);
        self.ui.set_page_height(extent.1 as f32);
        self.ui.set_tiles(model(shown));
        if let Some(y) = reply.reveal {
            let low = extent.1.saturating_sub(area.height) as f32;
            self.ui.set_scroll_y(-(y as f32 - area.height as f32 / 3.).clamp(0., low));
        }
        if let Event::Find(term) = event {
            self.page.find.take();
            self.found(&term, reply.matches);
        }
        self.draw();
    }

    pub fn find_page(&self, term: &str) {
        if self.page.session.borrow().is_none() || term.len() > 8192 { return self.found(term, 0); }
        self.page.find.replace(Some(term.into()));
        self.enqueue(Event::Find(term.into()));
    }

    pub fn find_page_next(&self, forward: bool) { self.enqueue(Event::Next(forward)); }

    fn press(&self, x: f32, y: f32) {
        let now = Instant::now();
        let near = |&(at, px, py, _): &(Instant, f32, f32, u32)| now.duration_since(at) < DOUBLE_CLICK && (x - px).hypot(y - py) <= 5.;
        let count = self.page.clicks.get().filter(near).map_or(1, |c| c.3 + 1);
        self.page.clicks.set(Some((now, x, y, count)));
        self.page.press.set(Some(Press { x, y, single: count == 1, moved: false }));
        self.enqueue(Event::Begin(x, y, match count { 1 => Unit::Character, 2 => Unit::Word, _ => Unit::Line }));
    }

    fn drag(&self, x: f32, y: f32) {
        let Some(at) = self.page.press.get() else { return };
        if at.moved || (x - at.x).hypot(y - at.y) > 3. {
            self.page.press.set(Some(Press { moved: true, ..at }));
            self.enqueue(Event::Extend(x, y));
        }
    }

    fn release(&self, x: f32, y: f32, touch: bool) {
        let Some(at) = self.page.press.take() else { return };
        if at.moved || (x - at.x).hypot(y - at.y) > 3. { return self.enqueue(Event::Extend(x, y)); }
        if !at.single { return; }
        // A touch that scrolls must not select a word.
        if touch { self.enqueue(Event::Begin(at.x, at.y, Unit::Word)); }
        self.enqueue(Event::Click(at.x, at.y));
    }

    #[cfg(test)]
    pub fn body_size(&self) -> (f32, f32) { (self.page.size.get().0, self.page.size.get().1) }

    #[cfg(test)]
    pub fn page_ready(&self) -> bool { self.ui.get_page() && !self.page.tiles.borrow().frames.is_empty() && self.page.tiles.borrow().next(self.area()).is_none() }

    #[cfg(all(test, target_os = "linux"))]
    pub fn worker_pid(&self) -> u32 { self.page.session.borrow().as_ref().expect("worker").child.id() }

    #[cfg(test)]
    pub fn kill_worker(&self) {
        self.page.session.borrow_mut().as_mut().expect("worker").child.kill().expect("kill");
        self.enqueue(Event::Draw);
    }
}
