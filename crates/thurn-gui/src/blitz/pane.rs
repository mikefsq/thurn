use super::tiles::Canvas;
use crate::html_api::{OnHover, OnLink};
use gtk::{gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    process::Child,
    rc::Rc,
    time::Duration,
};
use thurn_blitz::{Area, Event, Input, Mode, Palette, Reply, Unit, inspect_links, line_width_css};

type Done = Box<dyn FnOnce(bool, Option<thurn_render::Rendered>) -> bool>;
type Counter = Box<dyn Fn(u32)>;

struct Session {
    child: Child,
    queue: VecDeque<Event>,
    wake: async_channel::Sender<()>,
    done: Option<Done>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Killing the PID namespace's supervisor also kills its renderer.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct Pane {
    pub scroll: gtk::ScrolledWindow,
    pub(super) canvas: Canvas,
    pub zoom: Cell<f32>,
    pub wheel: Cell<f64>,
    pub link: OnLink,
    pub hover: OnHover,
    pub selection: RefCell<Option<String>>,
    count: RefCell<Option<(String, Counter)>>,
    clean: RefCell<Option<(Input, gdk::RGBA)>>,
    width: Cell<thurn_core::config::ReadingWidth>,
    original: Cell<Option<Palette>>,
    sender_colors: Cell<bool>,
    message: Cell<Option<i64>>,
    pub fallback: RefCell<Option<Box<dyn FnOnce()>>>,
    session: RefCell<Option<Session>>,
}

impl Pane {
    pub fn new(link: OnLink, hover: OnHover) -> Rc<Self> {
        let scroll = gtk::ScrolledWindow::builder().focusable(true).hexpand(true).vexpand(true).build();
        let canvas = Canvas::new();
        canvas.set_direction(gtk::TextDirection::Ltr);
        scroll.set_child(Some(&canvas));
        let pane = Rc::new(Self {
            scroll,
            canvas,
            link,
            hover,
            zoom: Cell::new(1.),
            wheel: Default::default(),
            selection: Default::default(),
            count: Default::default(),
            clean: Default::default(),
            width: Default::default(),
            original: Cell::new(None),
            sender_colors: Cell::new(false),
            message: Cell::new(None),
            fallback: Default::default(),
            session: Default::default(),
        });
        pane.controllers();
        pane
    }

    fn area(&self) -> Area {
        let x = self.scroll.hadjustment();
        let y = self.scroll.vadjustment();
        // The stack can still be showing the previous text message. Reflow
        // when GTK allocates the real viewport after the first frame.
        let size =
            |a: &gtk::Adjustment, initial| if a.page_size() > 1. { a.page_size().ceil() as u32 } else { initial };
        Area {
            width: size(&x, 800),
            height: size(&y, 500),
            scale: self.scroll.scale_factor() as u32,
            x: x.value() as u32,
            y: y.value() as u32,
            zoom: self.zoom.get(),
        }
    }

    pub fn draw(&self) {
        if let Some(s) = self.session.borrow().as_ref()
            && self.canvas.next(self.area()).is_some()
        {
            let _ = s.wake.try_send(());
        }
    }

    pub fn enqueue(&self, event: Event) {
        let mut slot = self.session.borrow_mut();
        let Some(s) = slot.as_mut() else { return };
        if matches!(event, Event::Colors(_)) {
            s.queue.retain(|e| !matches!(e, Event::Colors(_)));
        }
        // Keep pointer motion and scrollbar drags from filling a pipe.
        if let Some(last) = s.queue.back_mut()
            && matches!(
                (&*last, &event),
                (Event::Hover(..), Event::Hover(..))
                    | (Event::Draw, Event::Draw)
                    | (Event::Extend(..), Event::Extend(..))
                    | (Event::Find(_), Event::Find(_))
            )
        {
            *last = event;
        } else if s.queue.len() < 32 || matches!(event, Event::Colors(_)) {
            s.queue.push_back(event);
        }
        let _ = s.wake.try_send(());
    }

    pub fn release(&self) {
        self.session.take();
        self.fallback.take();
        self.count.take();
        self.clean.take();
        self.original.set(None);
        self.message.set(None);
        self.selection.take();
        self.canvas.clear();
    }

    fn palette(&self, bg: gdk::RGBA) -> Palette {
        let rgb = |c: gdk::RGBA| [c.red(), c.green(), c.blue()].map(|v| (v * 255.).round() as u8);
        Palette {
            bg: rgb(bg),
            fg: rgb(self.scroll.color()),
            link: rgb(crate::theme::link_color(&self.scroll, bg)),
        }
    }

    pub fn bind_colors(self: &Rc<Self>, action: &crate::preview::Action) {
        if self.original.get().is_none() {
            return;
        }
        let label = |button: &gtk::Button, sender| {
            let (icon, tip) =
                if sender { ("☾", "Use Thurn’s colors") } else { ("☀", "Show sender’s colors") };
            button.set_label(icon);
            button.set_tooltip_text(Some(tip));
            button.update_property(&[gtk::accessible::Property::Label(tip)]);
        };
        label(&action.button, self.sender_colors.get());
        action.button.set_visible(true);
        let weak = Rc::downgrade(self);
        action.bind(move |btn| {
            let Some(pane) = weak.upgrade() else { return };
            let Some(palette) = pane.original.get() else { return };
            let sender = !pane.sender_colors.get();
            pane.sender_colors.set(sender);
            label(btn, sender);
            pane.enqueue(Event::Colors((!sender).then_some(palette)));
        });
    }

    pub fn prepare(self: &Rc<Self>, message: i64, page: Input, bg: gdk::RGBA, done: Done) {
        if self.message.replace(Some(message)) != Some(message) {
            self.sender_colors.set(false);
        }
        self.original.set((page.mode == Mode::Original).then(|| self.palette(bg)));
        let bg = (page.mode != Mode::Original).then_some(bg);
        self.clean.replace(bg.filter(|_| page.fits()).map(|bg| (page.clone(), bg)));
        self.fallback.take();
        self.selection.take();
        self.count.take();
        self.start(page, bg, Some(done));
    }

    pub fn set_width(self: &Rc<Self>, width: thurn_core::config::ReadingWidth) {
        if self.width.replace(width) != width {
            let bg = self.clean.borrow().as_ref().map(|(_, bg)| *bg);
            if let Some(bg) = bg { self.refresh_theme(bg); }
        }
    }

    pub fn refresh_theme(self: &Rc<Self>, bg: gdk::RGBA) {
        if self.original.get().is_some() {
            let palette = self.palette(bg);
            if self.original.replace(Some(palette)) != Some(palette) && !self.sender_colors.get() {
                self.enqueue(Event::Colors(Some(palette)));
            }
            return;
        }
        let page = self.clean.borrow_mut().as_mut().map(|(page, color)| {
            *color = bg;
            page.clone()
        });
        if let Some(page) = page {
            self.selection.take();
            let done = self.session.borrow_mut().as_mut().and_then(|s| s.done.take());
            self.start(page, Some(bg), done);
        }
    }

    fn fail(&self, done: Option<Done>, body: Option<thurn_render::Rendered>) {
        let fallback = self.fallback.take();
        self.release();
        log::debug!("Showing text fallback for Blitz");
        if let Some(done) = done {
            done(false, body);
        } else if let Some(fallback) = fallback {
            fallback();
        }
    }

    fn start(self: &Rc<Self>, mut page: Input, bg: Option<gdk::RGBA>, done: Option<Done>) {
        self.session.take();
        if !page.fits() {
            return self.fail(done, None);
        }
        let Ok((child, mut pipes)) = super::launch() else { return self.fail(done, None) };
        if let Some(bg) = bg {
            page.css = crate::theme::theme_css(&self.scroll, bg);
            page.css.push_str(&line_width_css(self.width.get().columns()));
        }
        let (wake, rx) = async_channel::bounded(1);
        self.session.replace(Some(Session { child, wake, queue: VecDeque::new(), done }));
        let palette = self.original.get().filter(|_| !self.sender_colors.get());
        self.enqueue(palette.map_or(Event::Draw, |p| Event::Colors(Some(p))));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let init = gio::spawn_blocking(move || {
                let (accepted, body) = pipes.initialize(page)?;
                Ok::<_, anyhow::Error>((pipes, accepted, body))
            });
            let result = glib::future_with_timeout(Duration::from_secs(10), init).await;
            if rx.is_closed() {
                return;
            }
            let Ok(Ok(Ok((mut pipes, accepted, mut body)))) = result else {
                if let Some(p) = weak.upgrade() {
                    let done = p.session.borrow_mut().as_mut().and_then(|s| s.done.take());
                    p.fail(done, None);
                }
                return;
            };
            if !accepted {
                if let Some(p) = weak.upgrade() {
                    let done = p.session.borrow_mut().as_mut().and_then(|s| s.done.take());
                    p.fail(done, body);
                }
                return;
            }
            let mut initial = true;
            while rx.recv().await.is_ok() {
                if rx.is_closed() {
                    return;
                }
                loop {
                    let Some(p) = weak.upgrade() else { return };
                    let mut area = p.area();
                    // Interactive requests take priority over speculative painting.
                    let queued = p.session.borrow_mut().as_mut().unwrap().queue.pop_front();
                    let event = if let Some(event) = queued {
                        if initial && p.session.borrow().as_ref().unwrap().done.is_some() {
                            area.x = 0;
                            area.y = 0;
                        }
                        event
                    } else if let Some(tile) = p.canvas.next(area) {
                        area = tile;
                        Event::Draw
                    } else {
                        break;
                    };
                    drop(p);
                    let reset = std::mem::take(&mut initial) || !matches!(event, Event::Draw);
                    let task = gio::spawn_blocking(move || {
                        let (mut reply, pixels) = pipes.transact(area, &event)?;
                        let links = reply.clean_links.take().map(inspect_links).transpose()?;
                        Ok::<_, anyhow::Error>((pipes, event, reply, pixels, links))
                    });
                    let result = glib::future_with_timeout(Duration::from_secs(10), task).await;
                    if rx.is_closed() {
                        return;
                    }
                    let Some(p) = weak.upgrade() else { return };
                    let Ok(Ok(Ok((next, event, reply, pixels, links)))) = result else {
                        let done = p.session.borrow_mut().as_mut().and_then(|s| s.done.take());
                        p.fail(done, body.take());
                        return;
                    };
                    pipes = next;
                    let done = p.session.borrow_mut().as_mut().and_then(|s| s.done.take());
                    if let Some(done) = done {
                        if let (Some(body), Some(links)) = (&mut body, links) {
                            body.links = links;
                        }
                        let accepted = done(true, body.take());
                        if rx.is_closed() {
                            return;
                        }
                        if !accepted {
                            p.session.take();
                            return;
                        }
                        p.scroll.hadjustment().set_value(0.);
                        p.scroll.vadjustment().set_value(0.);
                    }
                    if rx.is_closed() {
                        return;
                    }
                    p.update(area, event, reply, pixels, reset);
                    if rx.is_closed() {
                        return;
                    }
                }
            }
        });
    }

    fn update(&self, a: Area, event: Event, r: Reply, pixels: Vec<u8>, reset: bool) {
        if r.unchanged {
            return;
        }
        let link = r.link.filter(|(uri, _)| thurn_render::browser::allowed_link(uri));
        match event {
            Event::Click(x, y) => {
                if let Some((uri, label)) = link {
                    (self.link)(&uri, &label, x.into(), y.into());
                }
                return;
            }
            Event::Hover(..) => {
                self.canvas.set_cursor_from_name(Some(if link.is_some() { "pointer" } else { "text" }));
                match link {
                    Some((uri, label)) => (self.hover)(Some(&uri), &label),
                    None => (self.hover)(None, ""),
                }
                return;
            }
            Event::Find(ref term) if self.count.borrow().as_ref().is_none_or(|(t, _)| term != t) => return,
            _ => (),
        }
        if !matches!(event, Event::Draw) {
            self.selection.replace(r.selection);
        }
        let (w, h) = a.dimensions().unwrap();
        let texture = gdk::MemoryTexture::new(
            w as i32,
            h as i32,
            gdk::MemoryFormat::R8g8b8,
            &glib::Bytes::from_owned(pixels),
            w as usize * 3,
        );
        let extent = (r.extent.0.max(a.width), r.extent.1.max(a.height));
        self.canvas.put(a, texture, extent, reset, self.area(), r.fixed);
        if let Some(y) = r.reveal {
            self.scroll.vadjustment().set_value((f64::from(y) - a.height as f64 / 3.).max(0.));
        }
        if matches!(event, Event::Find(_))
            && let Some((_, done)) = self.count.take()
        {
            done(r.matches);
        }
    }

    #[cfg(test)]
    pub fn frame_ready(&self) -> bool {
        self.canvas.ready()
    }

    #[cfg(test)]
    pub fn cache_ready(&self) -> bool {
        self.canvas.ready() && self.canvas.next(self.area()).is_none()
    }

    #[cfg(test)]
    pub fn cached_view(&self) -> bool {
        self.canvas.covers(self.area())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn worker_pid(&self) -> u32 {
        self.session.borrow().as_ref().unwrap().child.id()
    }

    #[cfg(test)]
    pub fn kill_worker(&self) {
        self.session.borrow_mut().as_mut().unwrap().child.kill().unwrap();
        self.enqueue(Event::Draw);
    }

    pub fn find(&self, text: &str, done: Counter) {
        if self.session.borrow().is_none() || text.len() > 8192 {
            return done(0);
        }
        self.count.replace(Some((text.into(), done)));
        self.enqueue(Event::Find(text.into()));
    }

    pub fn edit(&self, action: &str) -> bool {
        match action {
            "clipboard.copy" => {
                if let Some(s) = self.selection.borrow().as_ref() {
                    self.scroll.clipboard().set_text(s);
                }
            }
            "selection.select-all" => self.enqueue(Event::All),
            _ => return false,
        }
        true
    }

    pub fn scroll_by(&self, n: f64) {
        let a = self.scroll.vadjustment();
        a.set_value(a.value() + n);
    }
}

impl Pane {
    fn controllers(self: &Rc<Self>) {
        for adj in [self.scroll.hadjustment(), self.scroll.vadjustment()] {
            let weak = Rc::downgrade(self);
            adj.connect_value_changed(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.draw()
                }
            });
            let weak = Rc::downgrade(self);
            adj.connect_changed(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.draw()
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.scroll.connect_scale_factor_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.draw()
            }
        });
        // GTK counts presses using the desktop's double-click settings.
        // Group the gestures so the drag can continue when a click stops.
        let press = Rc::new(Cell::new(None));
        let click = gtk::GestureClick::builder().button(1).build();
        let weak = Rc::downgrade(self);
        let current = press.clone();
        click.connect_pressed(move |_, n, x, y| {
            let Some(p) = weak.upgrade() else { return };
            p.scroll.grab_focus();
            let unit = match n {
                1 => Unit::Character,
                2 => Unit::Word,
                _ => Unit::Line,
            };
            current.set(Some((x, y, n == 1, false)));
            p.enqueue(Event::Begin(x as f32, y as f32, unit));
        });
        self.scroll.add_controller(click.clone());
        let drag = gtk::GestureDrag::builder().button(1).build();
        let weak = Rc::downgrade(self);
        let current = press.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            if let Some((x, y, single, moved)) = current.get()
                && (moved || dx.hypot(dy) > 3.)
                && let Some(p) = weak.upgrade()
            {
                current.set(Some((x, y, single, true)));
                p.enqueue(Event::Extend((x + dx) as f32, (y + dy) as f32));
            }
        });
        let weak = Rc::downgrade(self);
        let current = press.clone();
        drag.connect_drag_end(move |gesture, dx, dy| {
            if let Some((x, y, single, moved)) = current.take()
                && let Some(p) = weak.upgrade()
            {
                if moved || dx.hypot(dy) > 3. {
                    p.enqueue(Event::Extend((x + dx) as f32, (y + dy) as f32));
                } else if single {
                    // Wait for release so a touch scroll doesn't select a word.
                    if gesture.current_event_device().is_some_and(|d| d.source() == gdk::InputSource::Touchscreen)
                    {
                        p.enqueue(Event::Begin(x as f32, y as f32, Unit::Word));
                    }
                    p.enqueue(Event::Click(x as f32, y as f32));
                }
            }
        });
        let current = press.clone();
        drag.connect_cancel(move |_, _| current.set(None));
        self.scroll.add_controller(drag.clone());
        click.group_with(&drag);
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            // Hover requests interleaved with every drag update would keep
            // the worker from coalescing movements to the latest endpoint.
            if press.get().is_none()
                && let Some(p) = weak.upgrade()
            {
                p.enqueue(Event::Hover(x as f32, y as f32));
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(p) = weak.upgrade() {
                (p.hover)(None, "")
            }
        });
        self.scroll.add_controller(motion);
        let menu = gtk::GestureClick::builder().button(3).build();
        let weak = Rc::downgrade(self);
        menu.connect_pressed(move |_, _, x, y| {
            if let Some(p) = weak.upgrade()
                && let Some(parent) = p.scroll.parent().and_downcast::<gtk::Box>()
            {
                crate::preview::reader_menu(&parent, x, y, p.selection.borrow().is_some());
            }
        });
        self.scroll.add_controller(menu);
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        wheel.connect_scroll(move |controller, _, dy| {
            if let Some(p) = weak.upgrade()
                && p.wheel.get() > 0.
                && controller.unit() == gdk::ScrollUnit::Wheel
            {
                p.scroll_by(20. * dy * p.wheel.get());
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.scroll.add_controller(wheel);
    }
}
