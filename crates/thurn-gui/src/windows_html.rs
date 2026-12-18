//! Windowed WebView2 inside a child HWND. All COM calls and callbacks
//! run on GTK's STA thread. Never pump a nested message loop to wait for Edge.
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetParent, HWND_BOTTOM, SWP_HIDEWINDOW,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW,
            SetWindowPos, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
        },
    },
    core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, Result, w},
};

pub type OnLink = Rc<dyn Fn(&str, &str, f64, f64)>;
pub type OnHover = Rc<dyn Fn(Option<&str>, &str)>;
type Prepared = Box<dyn FnOnce(bool) -> bool>;

unsafe extern "C" {
    fn gdk_win32_surface_get_handle(surface: *mut gdk::ffi::GdkSurface) -> HWND;
}

pub struct Apartment(());
pub fn init() -> Option<Apartment> {
    // Balance both S_OK and S_FALSE on the main thread at application exit.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .ok()
            .map(|_| Apartment(()))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// WebView2 handles native wheel input using the Windows scrolling preference.
pub fn set_wheel_lines(_: f64) {}

// Give each controller its own clipping and stacking boundary. Edge can
// reorder its children inside this host without reordering GTK surfaces.
struct Host {
    hwnd: HWND,
    parent: HWND,
}

impl Host {
    fn new(parent: HWND) -> Result<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE, w!("STATIC"), PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0, 0, 800, 600, Some(parent), None, None, None,
            )?
        };
        Ok(Self { hwnd, parent })
    }

    fn position(&self, bounds: Option<RECT>) -> Result<()> {
        let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | if bounds.is_some() {
            SWP_SHOWWINDOW
        } else {
            SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE
        };
        let rect = bounds.unwrap_or_default();
        unsafe {
            SetWindowPos(
                self.hwnd, Some(HWND_BOTTOM), rect.left, rect.top,
                rect.right - rect.left, rect.bottom - rect.top, flags,
            )
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Windows also destroys child HWNDs when GTK closes the toplevel.
        unsafe {
            if GetParent(self.hwnd).ok() == Some(self.parent) {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn local_bounds(rect: RECT) -> RECT {
    RECT { left: 0, top: 0, right: rect.right - rect.left, bottom: rect.bottom - rect.top }
}

struct View {
    host: Host,
    controller: ICoreWebView2Controller,
    web: ICoreWebView2,
    pending_page: Rc<RefCell<Option<String>>>,
    navigation: Rc<Cell<Option<u64>>>,
    bounds: Cell<Option<RECT>>,
    clean: Cell<bool>,
}
impl Drop for View {
    fn drop(&mut self) {
        // Close also removes all event handlers.
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

impl View {
    fn position(&self, bounds: Option<RECT>) {
        let previous = self.bounds.get();
        if previous == bounds {
            return;
        }
        unsafe {
            if let Some(rect) = bounds {
                let _ = self.controller.SetBounds(local_bounds(rect));
            }
            if previous.is_some() != bounds.is_some() {
                let _ = self.controller.SetIsVisible(bounds.is_some());
            }
            if self.host.position(bounds).is_ok() {
                self.bounds.set(bounds);
                let _ = self.controller.NotifyParentWindowPositionChanged();
            }
        }
    }

    fn configure(&self, reader: &Rc<Reader>, env: &ICoreWebView2Environment) -> Result<()> {
        // Install every restriction before loading even sanitized mail. Any
        // missing security interface causes the whole view to fall back to text.
        let web = &self.web;
        let mut token = 0;
        unsafe {
            self.controller.SetIsVisible(false)?;
            self.controller.SetBounds(reader.bounds().map(local_bounds).unwrap_or(RECT {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600,
            }))?;
            self.controller
                .cast::<ICoreWebView2Controller4>()?
                .SetAllowExternalDrop(false)?;
            let settings: ICoreWebView2Settings6 = web.Settings()?.cast()?;
            settings.SetIsScriptEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetAreDefaultScriptDialogsEnabled(false)?;
            // With page scripts disabled some runtimes suppress DOM listeners.
            // Handle right-click natively and never expose Edge's menu.
            let weak = Rc::downgrade(reader);
            web.cast::<ICoreWebView2_11>()?.add_ContextMenuRequested(
                &ContextMenuRequestedEventHandler::create(Box::new(move |sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetHandled(true)?;
                    let Some(web) = sender else { return Ok(()) };
                    let target = args.ContextMenuTarget()?;
                    let mut selected = BOOL::default();
                    target.HasSelection(&mut selected)?;
                    let mut at = windows::Win32::Foundation::POINT::default();
                    args.Location(&mut at)?;
                    let weak = weak.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(r) = weak.upgrade() && r.is_front(&web)
                            && let Some(widget) = r.widget.upgrade()
                        {
                            let scale = widget.scale_factor() as f64;
                            crate::preview::reader_menu(&widget, at.x as f64 / scale, at.y as f64 / scale, selected.as_bool());
                        }
                    });
                    Ok(())
                })), &mut token,
            )?;
            settings.SetAreDefaultContextMenusEnabled(true)?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetAreBrowserAcceleratorKeysEnabled(false)?;
            settings.SetIsPasswordAutosaveEnabled(false)?;
            settings.SetIsGeneralAutofillEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.SetIsPinchZoomEnabled(false)?;
            settings.SetIsSwipeNavigationEnabled(false)?;
            settings.SetIsBuiltInErrorPageEnabled(false)?;
            settings.SetIsWebMessageEnabled(true)?;

            let pending_page = self.pending_page.clone();
            let navigation = self.navigation.clone();
            let weak = Rc::downgrade(reader);
            web.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |sender, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let uri = CoTaskMemPWSTR::from(uri).to_string();
                        if let Some(page) = pending_page.take() {
                            // NavigateToString may report about:blank for *any* document.
                            // Serialize starts so only one submitted page can match it.
                            if let Some(r) = weak.upgrade()
                                && let Some(web) = sender.as_ref()
                                && r.back.borrow().as_ref().is_some_and(|v| v.web == *web)
                            {
                                if r.pending.borrow().as_ref().is_some_and(|p| p.page.is_some()) {
                                    glib::idle_add_local_once(move || r.navigate());
                                } else if matches_page(&uri, &page) {
                                    let mut id = 0;
                                    args.NavigationId(&mut id)?;
                                    navigation.set(Some(id));
                                    args.SetCancel(false)?;
                                }
                            }
                        } else if let Some(web) = sender {
                            preview_navigation(weak.clone(), web, uri);
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            web.add_FrameNavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        a.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let weak = Rc::downgrade(reader);
            web.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |sender, args| {
                    if let Some(a) = args {
                        a.SetHandled(true)?;
                        if let Some(web) = sender {
                            let mut uri = PWSTR::null();
                            a.Uri(&mut uri)?;
                            preview_navigation(weak.clone(), web, CoTaskMemPWSTR::from(uri).to_string());
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            web.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let modern = web.cast::<ICoreWebView2_18>()?;
            modern.add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        a.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            modern.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        a.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            // No network resources. Only the in-memory document and embedded
            // data URLs are needed, neither of which requires a network request.
            let blocked = env.CreateWebResourceResponse(None, 403, w!("Forbidden"), w!(""))?;
            web.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    if let Some(a) = args {
                        a.SetResponse(&blocked)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            web.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;

            let weak = Rc::downgrade(reader);
            web.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                    if let (Some(sender), Some(args)) = (sender, args) {
                        let mut json = PWSTR::null();
                        args.WebMessageAsJson(&mut json)?;
                        let json = CoTaskMemPWSTR::from(json).to_string();
                        let weak = weak.clone();
                        glib::idle_add_local_once(move || {
                            if let Some(r) = weak.upgrade()
                                && r.is_front(&sender)
                            {
                                r.link_event(&json);
                            }
                        });
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let weak = Rc::downgrade(reader);
            web.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                    if let (Some(web), Some(args)) = (sender, args) {
                        let mut success = BOOL::default();
                        args.IsSuccess(&mut success)?;
                        let mut id = 0;
                        args.NavigationId(&mut id)?;
                        let weak = weak.clone();
                        glib::idle_add_local_once(move || {
                            if let Some(r) = weak.upgrade()
                                && r.is_loading(&web, id)
                            {
                                r.loaded(web, success.as_bool(), id);
                            }
                        });
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let weak = Rc::downgrade(reader);
            web.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |sender, _| {
                    let weak = weak.clone();
                    glib::idle_add_local_once(move || {
                        if let (Some(r), Some(web)) = (weak.upgrade(), sender) {
                            if r.is_front(&web) {
                                r.front.take();
                                if let Some(show) = r.fallback.take() {
                                    show();
                                }
                            } else if r.back.borrow().as_ref().is_some_and(|v| v.web == web) {
                                r.fail();
                            }
                        }
                    });
                    Ok(())
                })),
                &mut token,
            )?;
        }
        Ok(())
    }
}

// NavigateToString reports either about:blank or the encoded HTML, depending
// on the runtime. Only the single pending host document may navigate.
fn matches_page(uri: &str, page: &str) -> bool {
    uri == "about:blank" || uri.strip_prefix("data:text/html;charset=utf-8;base64,")
        .is_some_and(|data| data == glib::base64_encode(page.as_bytes()).as_str())
}

// Some runtimes also suppress the host's DOM listeners with scripting disabled.
// Keep the navigation cancelled and ask the displayed document for the link
// label and position. Only an actual anchor can trigger a preview.
fn preview_navigation(weak: std::rc::Weak<Reader>, web: ICoreWebView2, uri: String) {
    if !uri.starts_with("https://") && !uri.starts_with("http://") && !uri.starts_with("mailto:") {
        return;
    }
    glib::idle_add_local_once(move || {
        if !weak.upgrade().is_some_and(|r| r.is_front(&web)) {
            return;
        }
        let js = format!(r#"(() => {{
            const uri = {};
            const hit = document.querySelector('a[href]:hover') || document.activeElement;
            const a = hit?.href === uri ? hit : Array.from(document.links).find(a => a.href === uri);
            if (!a) return null;
            const rect = a.getBoundingClientRect();
            return ['link', uri, a.innerText || '', rect.left + rect.width/2, rect.bottom];
        }})()"#, serde_json::json!(uri));
        let sender = web.clone();
        execute(&web, &js, move |json| {
            if let Some(r) = weak.upgrade() && r.is_front(&sender) {
                r.link_event(&json);
            }
        });
    });
}

// Only the host runs script. Message-provided scripts stay disabled, including
// event attributes. Link events can only preview a destination in Thurn.
const BRIDGE: &str = r#"(() => {
    const send = (kind, e, a) => chrome.webview.postMessage(
        [kind, a?.href || '', a?.innerText || '', e.clientX, e.clientY]);
    for (const type of ['click', 'auxclick', 'mouseover', 'mouseout']) {
        document.addEventListener(type, e => {
            const a = e.target.closest?.('a[href]');
            if (!a || (type === 'auxclick' && e.button === 2)) return;
            if (type === 'mouseover') send('hover', e, a);
            else if (type === 'mouseout') send('hover', e, null);
            else { e.preventDefault(); send('link', e, a); }
        }, true);
    }
    document.addEventListener('dragstart', e => e.preventDefault(), true);
    return true;
})()"#;

struct Pending {
    page: Option<String>,
    clean: bool,
    done: Prepared,
    timer: glib::SourceId,
}

// Keep one hidden staging view. Only swap it with the visible view when the
// reader job accepts both body and headers. Superseded jobs cannot swap in.
struct Reader {
    widget: glib::WeakRef<gtk::Box>,
    link: OnLink,
    hover: OnHover,
    env: RefCell<Option<ICoreWebView2Environment>>,
    creating: Cell<Option<std::time::Instant>>,
    unavailable: Cell<bool>,
    front: RefCell<Option<View>>,
    back: RefCell<Option<View>>,
    pending: RefCell<Option<Pending>>,
    fallback: RefCell<Option<Box<dyn FnOnce()>>>,
    clock: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
    query: RefCell<String>,
    zoom: Cell<f64>,
}

impl Reader {
    fn is_front(&self, web: &ICoreWebView2) -> bool {
        self.front.borrow().as_ref().is_some_and(|v| v.web == *web)
    }

    fn is_loading(&self, web: &ICoreWebView2, id: u64) -> bool {
        self.pending.borrow().as_ref().is_some_and(|p| p.page.is_none())
            && self.back.borrow().as_ref().is_some_and(|v| v.web == *web && v.navigation.get() == Some(id))
    }

    fn link_event(&self, json: &str) {
        if !self.widget.upgrade().is_some_and(|w| w.is_mapped()) { return; }
        type Event = (String, String, String, f64, f64);
        let Ok((kind, uri, label, x, y)) = serde_json::from_str::<Event>(json) else {
            return;
        };
        match kind.as_str() {
            "hover" => (self.hover)((!uri.is_empty()).then_some(uri.as_str()), &label),
            "link" if !uri.is_empty() => (self.link)(&uri, &label, x * self.zoom.get(), y * self.zoom.get()),
            _ => (),
        }
    }

    fn bounds(&self) -> Option<RECT> {
        let widget = self.widget.upgrade().filter(|w| w.is_mapped())?;
        let native = widget.native()?;
        let root = native.upcast_ref::<gtk::Widget>();
        let mut rect = widget.compute_bounds(root)?;
        if let Some(clip) = widget
            .ancestor(gtk::Viewport::static_type())
            .and_then(|v| v.compute_bounds(root))
        {
            rect = rect.intersection(&clip)?;
        }
        if rect.width() < 1. || rect.height() < 1. {
            return None;
        }
        // compute_bounds is relative to the GTK root. Include the window's
        // decoration inset when converting to parent HWND client pixels.
        let (dx, dy) = native.surface_transform();
        let scale = native.surface()?.scale();
        let px = |n: f32, offset: f64| ((f64::from(n) + offset) * scale).round() as i32;
        Some(RECT {
            left: px(rect.x(), dx),
            top: px(rect.y(), dy),
            right: px(rect.x() + rect.width(), dx),
            bottom: px(rect.y() + rect.height(), dy),
        })
    }

    fn position(&self) {
        if let Some(v) = self.front.borrow().as_ref() {
            v.position(self.bounds());
        }
    }

    fn unmap(&self) {
        if let Some((clock, id)) = self.clock.take() {
            clock.disconnect(id);
        }
        if let Some(v) = self.front.borrow().as_ref() {
            v.position(None);
        }
    }

    fn expire_page(&self) {
        // A late controller remains usable for the next selection.
        if let Some(p) = self.pending.take() {
            self.back.take();
            (p.done)(false);
        }
    }

    fn fail(&self) {
        self.back.take();
        if let Some(p) = self.pending.take() {
            p.timer.remove();
            (p.done)(false);
        }
    }

    fn unavailable(&self) {
        self.creating.set(None);
        self.unavailable.set(true);
        log::warn!("WebView2 unavailable, displaying mail as text");
        self.fail();
    }

    fn start(self: &Rc<Self>) -> Result<()> {
        if self.creating.get().is_some() {
            return Ok(());
        }
        self.creating.set(Some(std::time::Instant::now()));
        if self.env.borrow().is_some() {
            return self.create_controller();
        }
        let Ok(paths) = thurn_core::Paths::discover() else {
            self.unavailable();
            return Ok(());
        };
        let folder = HSTRING::from(paths.data_dir.join("WebView2").as_os_str());
        let weak = Rc::downgrade(self);
        let cb = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |status, env| {
            if let Some(r) = weak.upgrade().filter(|r| !r.unavailable.get()) {
                if let (Ok(()), Some(env)) = (status, env) {
                    r.env.replace(Some(env));
                    if r.create_controller().is_err() {
                        r.unavailable();
                    }
                } else {
                    r.unavailable();
                }
            }
            Ok(())
        }));
        unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, None, &cb) }
    }

    fn create_controller(self: &Rc<Self>) -> Result<()> {
        let Some(surface) = self.widget.upgrade().and_then(|w| w.native()).and_then(|n| n.surface()) else {
            self.creating.set(None);
            self.fail();
            return Ok(());
        };
        let host = Host::new(unsafe { gdk_win32_surface_get_handle(surface.as_ptr()) })?;
        let parent = host.hwnd;
        let weak = Rc::downgrade(self);
        let cb = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |status, controller| {
            let Some(r) = weak.upgrade().filter(|r| !r.unavailable.get()) else {
                if let Some(c) = controller {
                    unsafe {
                        let _ = c.Close();
                    }
                }
                return Ok(());
            };
            r.creating.set(None);
            if let (Ok(()), Some(controller)) = (status, controller)
                && let Ok(web) = unsafe { controller.CoreWebView2() }
            {
                let view = View {
                    host,
                    controller,
                    web,
                    pending_page: Rc::default(),
                    navigation: Rc::default(),
                    bounds: Cell::new(None),
                    clean: Cell::new(false),
                };
                if view.configure(&r, r.env.borrow().as_ref().unwrap()).is_ok() {
                    r.back.replace(Some(view));
                    r.navigate();
                    return Ok(());
                }
            }
            r.unavailable();
            Ok(())
        }));
        unsafe {
            let env = self
                .env
                .borrow()
                .as_ref()
                .unwrap()
                .cast::<ICoreWebView2Environment10>()?;
            let options = env.CreateCoreWebView2ControllerOptions()?;
            options.SetIsInPrivateModeEnabled(true)?;
            env.CreateCoreWebView2ControllerWithOptions(parent, &options, &cb)
        }
    }

    fn navigate(&self) {
        if self.back.borrow().as_ref().is_none_or(|v| v.pending_page.borrow().is_some()) {
            return;
        }
        let Some((page, clean)) = self
            .pending
            .borrow_mut()
            .as_mut()
            .and_then(|p| Some((p.page.take()?, p.clean)))
        else {
            return;
        };
        let result = {
            let back = self.back.borrow();
            let view = back.as_ref().unwrap();
            view.navigation.set(None);
            view.clean.set(clean);
            let html = HSTRING::from(&page);
            view.pending_page.replace(Some(page));
            unsafe {
                let _ = view.controller.SetZoomFactor(self.zoom.get());
                view.web.NavigateToString(&html)
            }
        };
        if result.is_err() {
            self.fail();
        }
    }

    fn loaded(self: &Rc<Self>, web: ICoreWebView2, success: bool, id: u64) {
        if !success {
            return self.fail();
        }
        let weak = Rc::downgrade(self);
        let sender = web.clone();
        execute(&web, BRIDGE, move |result| {
            if let Some(r) = weak.upgrade()
                && r.is_loading(&sender, id)
            {
                if result != "true" {
                    return r.fail();
                }
                let p = r.pending.take().unwrap();
                p.timer.remove();
                if !(p.done)(true) {
                    return;
                }
                let Some(view) = r.back.take() else { return };
                if let Some(old) = r.front.replace(Some(view)) {
                    old.position(None);
                    r.back.replace(Some(old));
                }
                r.position();
            }
        });
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.unmap();
        if let Some(p) = self.pending.take() {
            p.timer.remove();
        }
    }
}

fn execute(web: &ICoreWebView2, js: &str, done: impl FnOnce(String) + 'static) {
    let result = Rc::new(RefCell::new(Some(done)));
    let pending = result.clone();
    let cb = ExecuteScriptCompletedHandler::create(Box::new(move |_, value| {
        if let Some(done) = pending.take() {
            glib::idle_add_local_once(move || done(value));
        }
        Ok(())
    }));
    if unsafe { web.ExecuteScript(&HSTRING::from(js), &cb) }.is_err()
        && let Some(done) = result.take()
    {
        glib::idle_add_local_once(move || done(String::new()));
    }
}

pub struct HtmlView {
    pub widget: gtk::Box,
    reader: Rc<Reader>,
}

impl HtmlView {
    pub fn new(link: OnLink, hover: OnHover) -> Self {
        let widget = gtk::Box::builder().hexpand(true).vexpand(true).build();
        let reader = Rc::new(Reader {
            widget: widget.downgrade(),
            link,
            hover,
            env: RefCell::default(),
            creating: Cell::new(None),
            unavailable: Cell::new(false),
            front: RefCell::default(),
            back: RefCell::default(),
            pending: RefCell::default(),
            fallback: RefCell::default(),
            clock: RefCell::default(),
            query: RefCell::default(),
            zoom: Cell::new(1.),
        });
        let (copy, all) = (Rc::downgrade(&reader), Rc::downgrade(&reader));
        crate::preview::reader_actions(&widget, move || {
            let Some(reader) = copy.upgrade() else { return };
            if let Some(view) = reader.front.borrow().as_ref() {
                let widget = reader.widget.clone();
                execute(&view.web, "window.getSelection().toString()", move |json| {
                    if let Some(w) = widget.upgrade()
                        && let Ok(text) = serde_json::from_str::<String>(&json)
                        && !text.is_empty()
                    {
                        w.clipboard().set_text(&text);
                    }
                });
            }
        }, move || {
            if let Some(reader) = all.upgrade() && let Some(view) = reader.front.borrow().as_ref() {
                execute(&view.web, "window.getSelection().selectAllChildren(document.body)", |_| {});
            }
        });
        let weak = Rc::downgrade(&reader);
        widget.connect_map(move |w| {
            let Some(r) = weak.upgrade() else { return };
            let Some(clock) = w.frame_clock() else { return };
            let weak = weak.clone();
            let id = clock.connect_after_paint(move |_| {
                if let Some(r) = weak.upgrade() {
                    r.position();
                }
            });
            r.clock.replace(Some((clock, id)));
            r.position();
        });
        let weak = Rc::downgrade(&reader);
        widget.connect_unmap(move |_| {
            if let Some(r) = weak.upgrade() {
                r.unmap();
            }
        });
        Self { widget, reader }
    }

    pub fn available(&self) -> bool {
        !self.reader.unavailable.get()
    }

    pub fn prepare(&self, page: &str, bg: Option<gdk::RGBA>, done: impl FnOnce(bool) -> bool + 'static) {
        let r = &self.reader;
        if let Some(prev) = r.pending.take() {
            prev.timer.remove();
        }
        if r.creating.get().is_some_and(|start| start.elapsed() >= Duration::from_secs(120)) {
            r.unavailable();
        }
        if r.unavailable.get() {
            done(false);
            return;
        }
        let page = if let Some(bg) = bg {
            let css = crate::theme::theme_css(&self.widget, bg);
            page.replacen(
                "</head>",
                &format!(r#"<style id="thurn-theme">{css}</style></head>"#),
                1,
            )
        } else {
            page.to_owned()
        };
        // NavigateToString accepts at most 2 MiB. Never truncate a message.
        if page.contains('\0') || page.encode_utf16().count() >= 1024 * 1024 {
            done(false);
            return;
        }
        let weak = Rc::downgrade(r);
        let timer = glib::timeout_add_local_once(Duration::from_secs(15), move || {
            if let Some(r) = weak.upgrade() { r.expire_page(); }
        });
        r.pending.replace(Some(Pending {
            page: Some(page),
            clean: bg.is_some(),
            done: Box::new(done),
            timer,
        }));
        if r.back.borrow().is_some() {
            r.navigate();
        } else if r.start().is_err() {
            r.unavailable();
        }
    }

    pub fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered) {
        let (stack, text) = (p.stack.downgrade(), p.text.downgrade());
        let plain = body.plain_text();
        self.reader.fallback.replace(Some(Box::new(move || {
            if let (Some(stack), Some(text)) = (stack.upgrade(), text.upgrade())
                && stack.visible_child_name().as_deref() == Some("html")
            {
                text.buffer().set_text(&plain);
                stack.set_visible_child_name("text");
            }
        })));
    }

    pub fn refresh_theme(&self, bg: gdk::RGBA) {
        let css = serde_json::json!(crate::theme::theme_css(&self.widget, bg));
        for slot in [&self.reader.front, &self.reader.back] {
            if let Some(v) = slot.borrow().as_ref().filter(|v| v.clean.get()) {
                execute(
                    &v.web,
                    &format!("document.getElementById('thurn-theme').textContent={css}"),
                    |_| {},
                );
            }
        }
    }

    pub fn set_zoom(&self, zoom: f64) {
        self.reader.zoom.set(zoom);
        for slot in [&self.reader.front, &self.reader.back] {
            if let Some(v) = slot.borrow().as_ref() {
                unsafe {
                    let _ = v.controller.SetZoomFactor(zoom);
                }
            }
        }
    }

    fn script(&self, js: &str, done: impl FnOnce(String) + 'static) {
        let web = self.reader.front.borrow().as_ref().map(|v| v.web.clone());
        if let Some(web) = web {
            execute(&web, js, done);
        } else {
            done(String::new());
        }
    }
    pub fn scroll_lines(&self, n: f64) {
        self.script(&format!("window.scrollBy(0, {n} * 18)"), |_| {});
    }
    pub fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static) {
        self.script("window.getSelection().toString()", move |s| {
            done(serde_json::from_str::<String>(&s).ok().filter(|s| !s.trim().is_empty()))
        });
    }
    pub fn find(&self, text: &str, done: impl Fn(u32) + 'static) {
        self.reader.query.replace(text.to_owned());
        let q = serde_json::json!(text);
        self.script(&format!("(() => {{window.getSelection().removeAllRanges();const q={q};if(!q)return 0;window.find(q,false,false,true);return document.body.innerText.toLowerCase().split(q.toLowerCase()).length-1;}})()"),
            move |s| done(s.parse().unwrap_or(0)));
    }
    pub fn find_again(&self, forward: bool) {
        let q = serde_json::json!(&*self.reader.query.borrow());
        self.script(&format!("window.find({q},false,{},true)", !forward), |_| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::{
        Foundation::POINT,
        UI::WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetWindowRect, IsWindowVisible, WindowFromPoint,
        },
    };

    fn native_window(widget: &impl IsA<gtk::Native>) -> HWND {
        unsafe { gdk_win32_surface_get_handle(widget.surface().unwrap().as_ptr()) }
    }

    fn check_overlap(view: &HtmlView, owner: &gtk::Window, above: HWND) {
        let front = view.reader.front.borrow();
        let front = front.as_ref().unwrap();
        let host = front.host.hwnd;
        unsafe {
            let mut parent = HWND::default();
            front.controller.ParentWindow(&mut parent).unwrap();
            assert_eq!(parent, host);
            assert_eq!(GetAncestor(host, GA_ROOT), native_window(owner));
            assert!(IsWindowVisible(host).as_bool());
            let (mut a, mut b) = (RECT::default(), RECT::default());
            GetWindowRect(host, &mut a).unwrap();
            GetWindowRect(above, &mut b).unwrap();
            let (x, y) = (a.left.max(b.left), a.top.max(b.top));
            let (right, bottom) = (a.right.min(b.right), a.bottom.min(b.bottom));
            assert!(x < right && y < bottom, "no overlap: {a:?} {b:?}");
            let point = POINT { x: (x + right) / 2, y: (y + bottom) / 2 };
            assert_eq!(GetAncestor(WindowFromPoint(point), GA_ROOT), above);
        }
    }

    #[track_caller]
    fn wait_for(mut ready: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        let context = glib::MainContext::default();
        while !ready() {
            assert!(Instant::now() < until, "WebView2 callback timed out");
            if !context.iteration(false) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn evaluate(view: &HtmlView, script: &str) -> String {
        let value = Rc::new(RefCell::new(None));
        let result = value.clone();
        view.script(script, move |s| {
            result.replace(Some(s));
        });
        wait_for(|| value.borrow().is_some());
        value.take().unwrap()
    }

    fn load(view: &HtmlView, page: &str, bg: Option<gdk::RGBA>) {
        let loaded = Rc::new(Cell::new(None));
        let result = loaded.clone();
        view.prepare(page, bg, move |ok| {
            result.set(Some(ok));
            true
        });
        wait_for(|| loaded.get().is_some());
        assert_eq!(loaded.get(), Some(true), "Native WebView2 rendering is required");
        wait_for(|| {
            view.reader
                .front
                .borrow()
                .as_ref()
                .is_some_and(|v| v.bounds.get().is_some())
        });
    }

    #[test]
    fn only_the_submitted_document_matches() {
        assert!(matches_page("about:blank", "abc"));
        assert!(matches_page("data:text/html;charset=utf-8;base64,YWJj", "abc"));
        assert!(!matches_page("data:text/html;charset=utf-8;base64,YWJj", "xyz"));
        assert!(!matches_page("https://example.invalid/", "abc"));
    }

    #[test]
    #[ignore = "Requires a native Windows desktop and the Evergreen WebView2 Runtime"]
    fn webview2_reader() {
        let _sta = init().expect("STA");
        gtk::init().unwrap();
        let clicked = Rc::new(RefCell::new(String::new()));
        let link = clicked.clone();
        let view = HtmlView::new(
            Rc::new(move |uri, label, _, _| {
                link.replace(format!("{label} {uri}"));
            }),
            Rc::new(|_, _| {}),
        );
        let window = gtk::Window::builder()
            .default_width(600)
            .default_height(400)
            .child(&view.widget)
            .build();
        window.present();
        wait_for(|| view.widget.is_mapped());

        view.reader.creating.set(Some(std::time::Instant::now()));
        let expired = Rc::new(Cell::new(false));
        let flag = expired.clone();
        view.prepare("slow", None, move |ok| { flag.set(!ok); true });
        glib::MainContext::default().find_source_by_id(&view.reader.pending.borrow().as_ref().unwrap().timer)
            .expect("timeout").destroy();
        view.reader.expire_page();
        assert!(expired.get() && view.available());
        view.reader.creating.set(None);
        load(&view, "<p>first</p>", None);
        load(&view, "<p>second</p>", None);
        let back = view.reader.back.borrow().as_ref().unwrap().controller.as_raw();
        for i in 0..3 {
            view.prepare(&format!("<p>stale {i}</p>"), None, |_| panic!("published stale page"));
        }
        load(&view, "<p>latest</p>", None);
        assert_eq!(view.reader.front.borrow().as_ref().unwrap().controller.as_raw(), back);
        assert!(evaluate(&view, "document.body.innerText").contains("latest"));

        // Deliberately omit the sanitizer and CSP from this fixture to test
        // the independent native policy. The only possible request is local.
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let page = format!(
            r#"<html><body><script>window.ran=true</script>
            <img src="http://{}/pixel"><a href="https://example.invalid/">Review</a></body></html>"#,
            server.local_addr().unwrap()
        );
        load(&view, &page, None);
        let bounds = view.reader.bounds().unwrap();
        assert!(bounds.left >= 0 && bounds.top >= 0, "pane outside client area: {bounds:?}");
        assert_eq!(evaluate(&view, "typeof window.ran"), r#""undefined""#);
        assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        evaluate(&view, "document.querySelector('a').click()");
        wait_for(|| !clicked.borrow().is_empty());
        assert_eq!(clicked.take(), "Review https://example.invalid/");
        assert_eq!(evaluate(&view, "location.href"), r#""about:blank""#);

        assert!(view.widget.activate_action("reader.select-all", None).is_ok());
        assert!(evaluate(&view, "window.getSelection().toString()").contains("Review"));
        let web = view.reader.front.borrow().as_ref().unwrap().web.clone();
        for action in ["mousePressed", "mouseReleased"] {
            let params = serde_json::json!({"type":action, "button":"right", "x":30, "y":15, "clickCount":1});
            unsafe {
                web.CallDevToolsProtocolMethod(w!("Input.dispatchMouseEvent"), &HSTRING::from(params.to_string()),
                    &CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|result, _| result))).unwrap();
            }
        }
        drop(web);
        let popup = || view.widget.last_child().and_downcast::<gtk::PopoverMenu>();
        wait_for(|| popup().is_some_and(|p| p.is_mapped()));
        assert!(clicked.borrow().is_empty());
        popup().unwrap().popdown();
        wait_for(|| popup().is_none());

        // Finish a real navigation behind each surface. The new page must
        // be visible already, and Windows must hit the covering surface.
        let model = gio::Menu::new();
        model.append(Some("Copy"), Some("clipboard.copy"));
        let popup = gtk::PopoverMenu::from_model(Some(&model));
        popup.set_parent(&view.widget);
        popup.set_pointing_to(Some(&gdk::Rectangle::new(140, 100, 1, 1)));
        let other = gtk::Window::builder()
            .transient_for(&window)
            .title("Message")
            .default_width(500)
            .default_height(300)
            .build();
        for menu in [true, false] {
            let ready = Rc::new(Cell::new(false));
            let done = ready.clone();
            let body = if menu { "Behind menu" } else { "Behind message" };
            view.prepare(body, None, move |success| {
                done.set(success);
                true
            });
            if menu {
                popup.popup();
            } else {
                other.present();
            }
            wait_for(|| ready.get());
            assert_eq!(evaluate(&view, "document.body.innerText"), format!(r#""{body}""#));
            if menu {
                check_overlap(&view, &window, native_window(&popup));
                popup.popdown();
                wait_for(|| !popup.is_mapped());
            } else {
                check_overlap(&view, &window, native_window(&other));
                other.close();
            }
        }
        popup.unparent();

        let clean = thurn_render::browser::for_clean(
            r#"<p><a href="https://example.invalid/preview?a=1&amp;b=2">Clean reader</a></p>"#, &[], "",
        );
        load(&view, &clean, Some(gdk::RGBA::WHITE));
        assert_eq!(evaluate(&view, "document.body.innerText.trim()"), r#""Clean reader""#);
        assert_eq!(evaluate(&view, "!!document.querySelector('#thurn-theme')"), "true");
        evaluate(&view, "document.querySelector('a').click()");
        wait_for(|| !clicked.borrow().is_empty());
        assert_eq!(clicked.take(), "Clean reader https://example.invalid/preview?a=1&b=2");
        assert_eq!(evaluate(&view, "location.href"), r#""about:blank""#);
        let stale = Rc::new(Cell::new(false));
        let discarded = stale.clone();
        view.prepare(&clean, None, move |_| {
            discarded.set(true);
            false
        });
        let original = thurn_render::browser::for_viewer("<b>Original reader</b>", &[]);
        load(&view, &original, None);
        assert!(!stale.get());
        assert_eq!(
            evaluate(&view, "document.body.innerText.trim()"),
            r#""Original reader""#
        );
        window.close();
    }
}
