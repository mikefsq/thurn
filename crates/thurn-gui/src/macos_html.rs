//! GTK reserves the reader's space. AppKit owns the WKWebView in that space.
//! Both toolkits deliver these callbacks on the application main thread.
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    rc::Rc,
};

pub type OnLink = Rc<dyn Fn(&str, &str, f64, f64)>;
pub type OnHover = Rc<dyn Fn(Option<&str>, &str)>;
type Handle = *mut c_void;
type Event = extern "C" fn(Handle, *const c_char, *const c_char, *const c_char, f64, f64) -> bool;
type Prepared = Box<dyn FnOnce(bool) -> bool>;
type ResultFn = extern "C" fn(Handle, *const c_char);

#[repr(C)]
struct ThurnStyle {
    css: *const c_char,
    red: f32,
    green: f32,
    blue: f32,
}

unsafe extern "C" {
    fn gdk_macos_surface_get_native_window(surface: *mut gdk::ffi::GdkSurface) -> Handle;
    fn thurn_html_new(context: Handle, event: Event) -> Handle;
    fn thurn_html_position(handle: Handle, parent: Handle, x: f64, y: f64, w: f64, h: f64);
    fn thurn_html_drop(handle: Handle);
    fn thurn_html_loading(handle: Handle) -> bool;
    fn thurn_html_load(handle: Handle, page: *const c_char, style: ThurnStyle, zoom: f64);
    fn thurn_html_style(handle: Handle, style: ThurnStyle);
    fn thurn_html_zoom(handle: Handle, zoom: f64);
    fn thurn_html_scroll(handle: Handle, lines: f64);
    fn thurn_html_wheel_lines(lines: f64);
    fn thurn_html_select_all(handle: Handle);
    fn thurn_html_selection(handle: Handle, context: Handle, result: ResultFn);
    fn thurn_html_snapshot(handle: Handle, context: Handle, result: ResultFn);
    fn thurn_html_find(handle: Handle, text: *const c_char, context: Handle, result: ResultFn);
    fn thurn_html_find_again(handle: Handle, forward: bool);
}

pub fn set_wheel_lines(n: f64) {
    unsafe { thurn_html_wheel_lines(n) };
}

struct Callbacks {
    widget: glib::WeakRef<gtk::Box>,
    link: OnLink,
    hover: OnHover,
    prepared: RefCell<Option<Prepared>>,
    fallback: RefCell<Option<Box<dyn FnOnce()>>>,
}

extern "C" fn event(
    ctx: Handle,
    kind: *const c_char,
    href: *const c_char,
    label: *const c_char,
    x: f64,
    y: f64,
) -> bool {
    // SAFETY: the reader clears its context before the boxed callbacks drop.
    // WebKit owns the strings for the duration of this synchronous call.
    let c = unsafe { &*ctx.cast::<Callbacks>() };
    let Some(widget) = c.widget.upgrade() else {
        return false;
    };
    let (kind, href, label) = unsafe {
        (
            CStr::from_ptr(kind).to_bytes(),
            CStr::from_ptr(href).to_string_lossy(),
            CStr::from_ptr(label).to_string_lossy(),
        )
    };
    match kind {
        b"focus" => {
            widget.grab_focus();
        }
        b"selection" | b"menu" => crate::preview::reader_menu(&widget, x, y, kind == b"selection"),
        b"link" => (c.link)(&href, &label, x, y),
        b"hover" => (c.hover)((!href.is_empty()).then_some(href.as_ref()), &label),
        b"ready" | b"failed" => {
            let success = kind == b"ready";
            if !success {
                log::warn!("WKWebView could not display this message, using text");
            }
            if let Some(done) = c.prepared.take() {
                if !done(success) {
                    return false;
                }
            } else if !success && let Some(show) = c.fallback.take() {
                show();
            }
            // Position and reveal the native view with the next GTK paint.
            widget.queue_draw();
        }
        _ => (),
    }
    true
}

// WebKit completes selection and find requests once, including on failure.
// Box the callback independently so closing a pane cannot invalidate it.
fn completion<F: FnOnce(String) + 'static>(f: F) -> (Handle, ResultFn) {
    extern "C" fn finish<F: FnOnce(String)>(ctx: Handle, s: *const c_char) {
        let (done, text) = unsafe {
            (
                Box::from_raw(ctx.cast::<F>()),
                CStr::from_ptr(s).to_string_lossy().into_owned(),
            )
        };
        done(text);
    }
    (Box::into_raw(Box::new(f)).cast(), finish::<F>)
}

struct Reader {
    handle: Handle,
    callbacks: Box<Callbacks>,
    clock: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
}

impl Reader {
    fn copy(&self) {
        let Some(widget) = self.callbacks.widget.upgrade() else { return };
        let clipboard = widget.clipboard();
        let (ctx, callback) = completion(move |text| {
            if !text.is_empty() { clipboard.set_text(&text); }
        });
        unsafe { thurn_html_selection(self.handle, ctx, callback) };
    }

    fn hide(&self) {
        unsafe { thurn_html_position(self.handle, ptr::null_mut(), 0., 0., 0., 0.) };
    }

    fn position(&self, widget: &gtk::Box) {
        let Some(native) = widget.native() else {
            return self.hide();
        };
        let Some(surface) = native.surface() else {
            return self.hide();
        };
        let root = native.upcast_ref::<gtk::Widget>();
        let Some(mut rect) = widget.compute_bounds(root) else {
            return self.hide();
        };
        // The outer preview can scroll if the headers exceed the available height.
        if let Some(clip) = widget
            .ancestor(gtk::Viewport::static_type())
            .and_then(|v| v.compute_bounds(root))
        {
            let Some(visible) = rect.intersection(&clip) else {
                return self.hide();
            };
            rect = visible;
        }
        if rect.width() < 1. || rect.height() < 1. {
            return self.hide();
        }
        let (dx, dy) = native.surface_transform();
        // SAFETY: the surface keeps the borrowed native NSWindow alive for this call.
        unsafe {
            let parent = gdk_macos_surface_get_native_window(surface.as_ptr());
            thurn_html_position(
                self.handle,
                parent,
                f64::from(rect.x()) - dx,
                f64::from(rect.y()) - dy,
                rect.width().into(),
                rect.height().into(),
            );
        }
    }

    fn unmap(&self) {
        if let Some((clock, id)) = self.clock.take() {
            clock.disconnect(id);
        }
        self.hide();
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.unmap();
        unsafe { thurn_html_drop(self.handle) };
    }
}

pub struct HtmlView {
    pub widget: gtk::Box,
    reader: Rc<Reader>,
    zoom: Cell<f64>,
}

impl HtmlView {
    pub fn new(link: OnLink, hover: OnHover) -> Self {
        let widget = gtk::Box::builder()
            .hexpand(true)
            .vexpand(true)
            .focusable(true)
            .build();
        let callbacks = Box::new(Callbacks {
            widget: widget.downgrade(),
            link,
            hover,
            prepared: Default::default(),
            fallback: Default::default(),
        });
        let ctx = ptr::from_ref(&*callbacks).cast_mut().cast();
        let reader = Rc::new(Reader {
            handle: unsafe { thurn_html_new(ctx, event) },
            callbacks,
            clock: RefCell::default(),
        });
        let (copy, all) = (Rc::downgrade(&reader), Rc::downgrade(&reader));
        crate::preview::reader_actions(&widget, move || {
            if let Some(reader) = copy.upgrade() { reader.copy(); }
        }, move || {
            if let Some(reader) = all.upgrade() { unsafe { thurn_html_select_all(reader.handle) }; }
        });
        // Listen only to GTK frames already being painted. A permanent tick
        // callback would force the entire mail window to redraw while idle.
        let weak = Rc::downgrade(&reader);
        widget.connect_map(move |w| {
            let Some(r) = weak.upgrade() else { return };
            let Some(clock) = w.frame_clock() else { return };
            let weak = weak.clone();
            let id = clock.connect_after_paint(move |_| {
                if let Some(r) = weak.upgrade()
                    && let Some(w) = r.callbacks.widget.upgrade()
                {
                    r.position(&w);
                }
            });
            r.clock.replace(Some((clock, id)));
            r.position(w);
        });
        let weak = Rc::downgrade(&reader);
        widget.connect_unmap(move |_| {
            if let Some(r) = weak.upgrade() {
                r.unmap();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&reader);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(r) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if modifiers.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::META_MASK
                    | gdk::ModifierType::ALT_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
            let lines = match key {
                gdk::Key::Up => -1.,
                gdk::Key::Down => 1.,
                gdk::Key::Page_Up => -15.,
                gdk::Key::Page_Down => 15.,
                _ => return glib::Propagation::Proceed,
            };
            unsafe { thurn_html_scroll(r.handle, lines) };
            glib::Propagation::Stop
        });
        widget.add_controller(keys);
        Self {
            widget,
            reader,
            zoom: Cell::new(1.),
        }
    }

    pub fn begin_loading(&self) -> bool {
        // The native reader may already be detached (text, no selection,
        // or a collapsed preview). GTK handles loading in those cases.
        if self.widget.is_mapped() && unsafe { thurn_html_loading(self.reader.handle) } {
            self.reader.callbacks.prepared.take();
            self.reader.callbacks.fallback.take();
            return true;
        }
        false
    }

    pub fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered) {
        let (stack, text) = (p.stack.downgrade(), p.text.downgrade());
        let plain = body.plain_text();
        self.reader
            .callbacks
            .fallback
            .replace(Some(Box::new(move || {
                if let (Some(stack), Some(text)) = (stack.upgrade(), text.upgrade())
                    && stack.visible_child_name().as_deref() == Some("html")
                {
                    text.buffer().set_text(&plain);
                    stack.set_visible_child_name("text");
                }
            })));
    }

    // Keep the CSS alive until the native call has copied the entire style.
    fn with_style(&self, bg: Option<gdk::RGBA>, apply: impl FnOnce(ThurnStyle)) {
        let css = bg.map(|bg| CString::new(crate::theme::theme_css(&self.widget, bg)).unwrap());
        let bg = bg.unwrap_or(gdk::RGBA::WHITE);
        apply(ThurnStyle {
            css: css.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            red: bg.red(),
            green: bg.green(),
            blue: bg.blue(),
        });
    }

    pub fn prepare(
        &self,
        page: &str,
        bg: Option<gdk::RGBA>,
        done: impl FnOnce(bool) -> bool + 'static,
    ) {
        let page =
            CString::new(page).unwrap_or_else(|_| CString::new(page.replace('\0', "�")).unwrap());
        self.reader.callbacks.prepared.replace(Some(Box::new(done)));
        // SAFETY: the bridge copies page and style before returning.
        self.with_style(bg, |style| unsafe {
            thurn_html_load(self.reader.handle, page.as_ptr(), style, self.zoom.get())
        });
    }

    pub fn refresh_theme(&self, bg: gdk::RGBA) {
        self.with_style(Some(bg), |style| unsafe {
            thurn_html_style(self.reader.handle, style)
        });
    }

    pub fn set_zoom(&self, z: f64) {
        self.zoom.set(z);
        unsafe { thurn_html_zoom(self.reader.handle, z) };
    }

    pub fn scroll_lines(&self, n: f64) {
        unsafe { thurn_html_scroll(self.reader.handle, n) };
    }

    pub fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static) {
        let (ctx, callback) = completion(move |s| done((!s.trim().is_empty()).then_some(s)));
        unsafe { thurn_html_selection(self.reader.handle, ctx, callback) };
    }

    pub fn snapshot(
        &self,
        window: &impl IsA<gtk::Widget>,
        snap: gtk::Snapshot,
        done: impl FnOnce(gtk::Snapshot) + 'static,
    ) {
        let Some(rect) = self.widget.compute_bounds(window) else {
            return done(snap);
        };
        let (ctx, callback) = completion(move |png| {
            if !png.is_empty()
                && let Ok(texture) =
                    gdk::Texture::from_bytes(&glib::Bytes::from_owned(glib::base64_decode(&png)))
            {
                snap.append_texture(&texture, &rect);
            }
            done(snap);
        });
        unsafe { thurn_html_snapshot(self.reader.handle, ctx, callback) };
    }

    pub fn edit(&self, action: &str) -> bool {
        if !self.widget.has_focus() {
            return false;
        }
        match action {
            "selection.select-all" => unsafe { thurn_html_select_all(self.reader.handle) },
            "clipboard.copy" => self.reader.copy(),
            _ => return false,
        }
        true
    }

    pub fn find(&self, text: &str, done: impl Fn(u32) + 'static) {
        let Ok(text) = CString::new(text) else {
            return done(0);
        };
        let (ctx, callback) = completion(move |s| done(s.parse().unwrap_or(0)));
        unsafe { thurn_html_find(self.reader.handle, text.as_ptr(), ctx, callback) };
    }

    pub fn find_again(&self, forward: bool) {
        unsafe { thurn_html_find_again(self.reader.handle, forward) };
    }
}
