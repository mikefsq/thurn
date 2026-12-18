//! Display sanitized HTML offline in WebKit. Link activation reports the destination for inspection.

use gtk::prelude::*;
use gtk::glib;
use futures_util::{future::{LocalBoxFuture, Shared}, FutureExt};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use webkit6::prelude::*;

thread_local! {
    /// Read when creating a WebKit view.
    static SMOOTH: Cell<bool> = const { Cell::new(true) };
    /// Zero delegates wheel scrolling to WebKit.
    static WHEEL_LINES: Cell<f64> = const { Cell::new(0.0) };
}

/// Set lines per wheel step. Zero restores WebKit scrolling.
pub fn set_wheel_lines(n: f64) {
    WHEEL_LINES.with(|w| w.set(n));
}

/// Apply this preference to newly created views.
pub fn set_smooth_scrolling(on: bool) {
    SMOOTH.with(|s| s.set(on));
}

type Fallback = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

/// Message pane that reuses a WebKit view across page loads.
pub struct HtmlView {
    /// Stable GTK container for the embedded view.
    pub widget: gtk::Box,
    pending: Rc<RefCell<Option<PendingPage>>>,
    current: RefCell<Option<webkit6::WebView>>,
    protected: Rc<Cell<bool>>,
    generation: Rc<Cell<u64>>,
    crashes: Rc<Cell<u8>>,
    fallback: Fallback,
    parts: Option<(webkit6::Settings, webkit6::NetworkSession)>,
    on_link: OnLink,
    on_hover: OnHover,
    on_count: CountFn,
    zoom: Cell<f64>,
    /// Background sampled from the GTK message pane.
    bg: Rc<Cell<gtk::gdk::RGBA>>,
    /// Only Clean pages get an application style sheet.
    style: RefCell<Option<String>>,
    /// Cached HTML and Clean-mode flag for redisplay.
    page: Rc<RefCell<Option<(String, bool)>>>,
}

struct PendingPage {
    started: bool,
    failed: bool,
    done: Box<dyn FnOnce(bool) -> bool>,
}

/// Receives the destination, visible label, and click coordinates.
pub type OnLink = Rc<dyn Fn(&str, &str, f64, f64)>;
/// Callback for the asynchronous search result count.
type CountFn = Rc<RefCell<Option<Box<dyn Fn(u32)>>>>;
/// Receives the hovered destination and its visible label.
pub type OnHover = Rc<dyn Fn(Option<&str>, &str)>;

impl HtmlView {
    pub fn new(on_link: OnLink, on_hover: OnHover) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.set_hexpand(true);
        let h = Self {
            widget,
            pending: Default::default(),
            current: RefCell::new(None),
            protected: Default::default(),
            generation: Default::default(),
            crashes: Default::default(),
            fallback: Default::default(),
            parts: crate::html_enabled().then(locked_parts),
            on_link,
            on_hover,
            on_count: Default::default(),
            zoom: Cell::new(1.0),
            bg: Rc::new(Cell::new(gtk::gdk::RGBA::new(0.22, 0.24, 0.29, 1.0))),
            style: Default::default(),
            page: Default::default(),
        };
        if h.parts.is_some() { h.fresh_view(); }
        h
    }

    pub fn view(&self) -> webkit6::WebView {
        let view = self.current.borrow().clone();
        view.unwrap_or_else(|| self.fresh_view())
    }

    /// Release the page and WebKit process when the Mail window is closed.
    pub fn release(&self) {
        self.generation.set(self.generation.get() + 1);
        self.protected.set(false);
        self.fallback.take();
        self.pending.take();
        self.on_count.take();
        self.page.take();
        self.style.take();
        if let Some(view) = self.current.take() {
            view.stop_loading();
            self.widget.remove(&view);
            view.try_close();
        }
    }

    fn fresh_view(&self) -> webkit6::WebView {
        let (settings, session) = self.parts.as_ref().expect("WebKit sandbox required");
        settings.set_enable_smooth_scrolling(SMOOTH.with(Cell::get));
        let view = web_view(settings, session, true);
        view.set_vexpand(true);
        view.set_hexpand(true);
        // Place the link panel at the click position.
        let pointer = Rc::new(Cell::new((0.0, 0.0)));
        let motion = gtk::EventControllerMotion::new();
        let p = pointer.clone();
        motion.connect_motion(move |_, x, y| p.set((x, y)));
        view.add_controller(motion);

        // Intercept navigation so activating a link only reveals its destination.
        let hovered = Rc::new(RefCell::new(None::<(String, String)>));
        let (p, on_link, target) = (pointer.clone(), self.on_link.clone(), hovered.clone());
        view.connect_decide_policy(move |view, decision, kind| {
            match kind {
                webkit6::PolicyDecisionType::NavigationAction | webkit6::PolicyDecisionType::NewWindowAction => {
                    let Some(nav) = decision.downcast_ref::<webkit6::NavigationPolicyDecision>() else {
                        decision.ignore();
                        return true;
                    };
                    let mut action = nav.navigation_action();
                    let Some(action) = action.as_mut() else { decision.ignore(); return true };
                    let mouse = action.mouse_button() != 0;
                    let uri = action.request().and_then(|r| r.uri()).map(|u| u.to_string()).unwrap_or_default();
                    decision.ignore();
                    if action.navigation_type() == webkit6::NavigationType::LinkClicked && action.is_user_gesture()
                        && matches!(uri.split_once(':').map(|p| p.0), Some("http" | "https" | "mailto")) {
                        let (x, y) = p.get();
                        let label = target.borrow().as_ref().filter(|(href, _)| mouse && href == &uri).map(|(_, label)| label.clone());
                        if let Some(label) = label {
                            on_link(&uri, &label, x, y);
                        } else {
                            // Keyboard activation uses the focused anchor, independent of the pointer.
                            let on_link = on_link.clone();
                            let focused = "(() => { const a = document.activeElement?.closest('a[href]'); return a ? a.href + '\\n' + a.innerText : ''; })()";
                            view.evaluate_javascript(focused, None, None, None::<&gtk::gio::Cancellable>, move |result| {
                                let text = result.ok().filter(|v| v.is_string()).map(|v| v.to_str().to_string()).unwrap_or_default();
                                let label = text.split_once('\n').filter(|(href, _)| *href == uri).map(|(_, label)| label).unwrap_or("");
                                on_link(&uri, label, x, y);
                            });
                        }
                    }
                }
                _ => decision.ignore(),
            }
            true
        });
        let on_hover = self.on_hover.clone();
        view.connect_mouse_target_changed(move |_, hit, _| {
            let link = hit.context_is_link().then(|| hit.link_uri()).flatten();
            let label = hit.link_label();
            let label = label.as_deref().unwrap_or("");
            *hovered.borrow_mut() = link.as_ref().map(|uri| (uri.to_string(), label.to_string()));
            on_hover(link.as_deref(), label);
        });
        let command = |name: &'static str| {
            let weak = view.downgrade();
            move || {
                if let Some(view) = weak.upgrade() { view.execute_editing_command(name); }
            }
        };
        crate::preview::reader_actions(&self.widget, command(webkit6::EDITING_COMMAND_COPY.as_str()),
            command(webkit6::EDITING_COMMAND_SELECT_ALL.as_str()));
        view.connect_context_menu(move |view, menu, hit| {
            let selected = hit.context_is_selection()
                || menu.items().iter().any(|item| item.stock_action() == webkit6::ContextMenuAction::Copy);
            if let Some(widget) = view.parent().and_downcast::<gtk::Box>() {
                let (x, y) = pointer.get();
                crate::preview::reader_menu(&widget, x, y, selected);
            }
            true
        });
        if let Some(fc) = view.find_controller() {
            let c = self.on_count.clone();
            fc.connect_counted_matches(move |_, n| {
                if let Some(f) = c.borrow().as_ref() {
                    f(n);
                }
            });
            let c = self.on_count.clone();
            fc.connect_failed_to_find_text(move |_| {
                if let Some(f) = c.borrow().as_ref() {
                    f(0);
                }
            });
        }
        let (pg, bg) = (self.page.clone(), self.bg.clone());
        let (pending, crashes, fallback) = (self.pending.clone(), self.crashes.clone(), self.fallback.clone());
        let (generation, protected) = (self.generation.clone(), self.protected.clone());
        view.connect_web_process_terminated(move |v, reason| {
            if reason == webkit6::WebProcessTerminationReason::TerminatedByApi || !protected.get() || v.parent().is_none() { return; }
            if pg.borrow().is_none() { return; }
            log::warn!("WebKit page process ended ({reason:?})");
            generation.set(generation.get() + 1);
            if crashes.replace(1) == 0 {
                if let Some(page) = pending.borrow_mut().as_mut() { page.started = false; page.failed = false; }
                let (html, clean) = pg.borrow().clone().unwrap();
                v.set_background_color(&if clean { bg.get() } else { gtk::gdk::RGBA::WHITE });
                v.load_html(&html, Some("about:blank"));
            } else {
                pg.take();
                if let Some(page) = pending.take() { (page.done)(false); }
                else if let Some(show) = fallback.take() { show(); }
            }
        });
        // Override discrete wheel steps while preserving continuous touchpad scrolling.
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        wheel.connect_scroll(|c, _, dy| {
            let lines = WHEEL_LINES.with(Cell::get);
            if lines <= 0.0 || c.unit() != gtk::gdk::ScrollUnit::Wheel {
                return gtk::glib::Propagation::Proceed;
            }
            // The view owns the controller. Capturing it would keep the renderer alive.
            let Some(view) = c.widget().and_downcast::<webkit6::WebView>() else {
                return gtk::glib::Propagation::Proceed;
            };
            scroll_by_lines(&view, dy * lines);
            gtk::glib::Propagation::Stop
        });
        view.add_controller(wheel);
        let pending = self.pending.clone();
        view.connect_load_failed(move |_, _, _, _| {
            if let Some(page) = pending.borrow_mut().as_mut().filter(|p| p.started) {
                page.failed = true;
                return true;
            }
            false
        });
        let pending = self.pending.clone();
        let generation = self.generation.clone();
        view.connect_load_changed(move |view, ev| {
            if view.parent().is_none() { return; }
            if ev == webkit6::LoadEvent::Started {
                if let Some(page) = pending.borrow_mut().as_mut() { page.started = true; }
            } else if ev == webkit6::LoadEvent::Finished && pending.borrow().as_ref().is_some_and(|p| p.started) {
                if pending.borrow().as_ref().unwrap().failed {
                    if let Some(page) = pending.take() { (page.done)(false); }
                    return;
                }
                let (pending, generation, id) = (pending.clone(), generation.clone(), generation.get());
                view.add_tick_callback(move |view, _| {
                    if id == generation.get() { Self::after_render(view, pending.clone(), generation.clone(), id); }
                    glib::ControlFlow::Break
                });
            }
        });
        view.set_zoom_level(self.zoom.get());
        if let Some(old) = self.current.replace(Some(view.clone())) {
            self.widget.remove(&old);
            old.try_close();
        }
        self.widget.append(&view);
        view
    }

    /// Measure the scroll distance in body-text lines. Negative values scroll up.
    pub fn scroll_lines(&self, n: f64) {
        if let Some(view) = self.current.borrow().as_ref() { scroll_by_lines(view, n); }
    }

    pub fn set_zoom(&self, z: f64) {
        self.zoom.set(z);
        if let Some(v) = self.current.borrow().as_ref() {
            v.set_zoom_level(z);
        }
    }

    /// Report the match count asynchronously through `done`.
    pub fn find(&self, text: &str, done: impl Fn(u32) + 'static) {
        let Some(fc) = self.current.borrow().as_ref().and_then(|view| view.find_controller()) else { return done(0) };
        if text.is_empty() {
            fc.search_finish();
            done(0);
            return;
        }
        let opts = (webkit6::FindOptions::CASE_INSENSITIVE | webkit6::FindOptions::WRAP_AROUND).bits();
        *self.on_count.borrow_mut() = Some(Box::new(done));
        fc.count_matches(text, opts, 1000);
        fc.search(text, opts, 1000);
    }

    pub fn find_again(&self, forward: bool) {
        if let Some(fc) = self.current.borrow().as_ref().and_then(|view| view.find_controller()) {
            if forward { fc.search_next() } else { fc.search_previous() }
        }
    }

    /// Open the print dialog, or write directly to PDF when `to_file` is set.
    pub fn print(page: &str, parent: &gtk::Window, to_file: Option<std::path::PathBuf>) {
        let view = bare_view();
        let (parent, page) = (parent.downgrade(), page.to_owned());
        glib::spawn_future_local(async move {
            let Some(parent) = parent.upgrade() else { return };
            if !protect(&view).await {
                gtk::AlertDialog::builder().message("Cannot print safely. WebKit content filtering is unavailable.").build().show(Some(&parent));
                return;
            }
            Self::print_ready(&view, &page, &parent, to_file);
        });
    }

    fn print_ready(view: &webkit6::WebView, page: &str, parent: &gtk::Window, to_file: Option<std::path::PathBuf>) {
        let holder = gtk::Window::builder().child(view).default_width(800).default_height(1000)
            .transient_for(parent).destroy_with_parent(true).build();
        let (parent, window) = (parent.downgrade(), holder.downgrade());
        let failed = window.clone();
        view.connect_load_failed(move |_, _, _, _| {
            if let Some(w) = failed.upgrade() { w.destroy(); }
            true
        });
        let ended = window.clone();
        view.connect_web_process_terminated(move |_, _| {
            if let Some(w) = ended.upgrade() { w.destroy(); }
        });
        let started = Cell::new(false);
        view.connect_load_changed(move |v, ev| {
            if ev != webkit6::LoadEvent::Finished || started.replace(true) { return; }
            let Some(holder) = window.upgrade() else { return };
            let Some(parent) = parent.upgrade() else { return holder.destroy() };
            let op = webkit6::PrintOperation::new(v);
            let failure = window.clone();
            op.connect_failed(move |_,e| {
                log::warn!("Printing: {e}");
                if let Some(w) = failure.upgrade() { w.destroy(); }
            });
            let end = window.clone();
            op.connect_finished(move |_| {
                if let Some(w) = end.upgrade() { w.destroy(); }
            });
            match &to_file {
                Some(path) => {
                    let ps = gtk::PrintSettings::new();
                    ps.set_printer("Print to File");
                    ps.set(gtk::PRINT_SETTINGS_OUTPUT_FILE_FORMAT, Some("pdf"));
                    ps.set(gtk::PRINT_SETTINGS_OUTPUT_URI, Some(&gtk::gio::File::for_path(path).uri()));
                    op.set_print_settings(&ps);
                    op.print();
                }
                None => {
                    if op.run_dialog(Some(&parent)) != webkit6::PrintOperationResponse::Print {
                        holder.destroy();
                    }
                }
            }
        });
        view.load_html(page, Some("about:blank"));
    }

    /// Return the selection for quoting in a reply. A blank selection yields None.
    pub fn selected_text(&self, done: impl FnOnce(Option<String>) + 'static) {
        let Some(view) = self.current.borrow().clone() else { return done(None) };
        view.evaluate_javascript("window.getSelection().toString()", None, None, None::<&gtk::gio::Cancellable>, move |r| {
            let text = r.ok().filter(|v| v.is_string()).map(|v| v.to_str().to_string()).filter(|s| !s.trim().is_empty());
            done(text);
        });
    }

    fn after_render(view: &webkit6::WebView, pending: Rc<RefCell<Option<PendingPage>>>, generation: Rc<Cell<u64>>, id: u64) {
        // Finished means the document loaded. Give WebKit a rendering pass
        // between two animation frames, then let GTK paint it under the cover.
        let rendered = view.call_async_javascript_function_future(
            "await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))); return true;",
            None, Some("thurn-preview"), None,
        );
        let weak = view.downgrade();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::glib::future_with_timeout(std::time::Duration::from_secs(5), rendered).await;
            let Some(view) = weak.upgrade() else { return };
            if generation.get() != id { return; }
            if !matches!(result, Ok(Ok(_))) {
                if let Some(page) = pending.take() { (page.done)(false); }
                return;
            }
            let painted = Cell::new(false);
            view.add_tick_callback(move |view, _| {
                if !painted.replace(true) {
                    view.queue_draw();
                    return gtk::glib::ControlFlow::Continue;
                }
                if generation.get() == id && let Some(page) = pending.take() {
                    (page.done)(true);
                }
                gtk::glib::ControlFlow::Break
            });
        });
    }

    pub fn prepare(&self, page: &str, bg: Option<gtk::gdk::RGBA>, done: impl FnOnce(bool) -> bool + 'static) {
        let clean = bg.is_some();
        if let Some(bg) = bg {
            self.bg.set(bg);
        }
        *self.page.borrow_mut() = Some((page.to_string(), clean));
        log::debug!("webkit: {} page ({} bytes)", if clean { "clean" } else { "original" }, page.len());
        // Reusing the view avoids starting a WebKit process for each message.
        let view = self.view();
        self.pending.replace(Some(PendingPage { started: false, failed: false, done: Box::new(done) }));
        self.set_style(clean.then(|| crate::theme::theme_css(&self.widget, self.bg.get())));
        view.set_background_color(&if clean { self.bg.get() } else { gtk::gdk::RGBA::WHITE });
        self.crashes.set(0);
        self.fallback.take();
        let id = self.generation.get() + 1;
        self.generation.set(id);
        if self.protected.get() {
            view.load_html(page, Some("about:blank"));
            return;
        }
        let (generation, protected, pending, pg) = (self.generation.clone(), self.protected.clone(), self.pending.clone(), self.page.clone());
        let view = view.downgrade();
        glib::spawn_future_local(async move {
            let filter = offline_filter().await;
            let Some(view) = view.upgrade() else { return };
            if generation.get() != id { return; }
            if let (Some(filter), Some(manager)) = (filter, view.user_content_manager()) {
                manager.add_filter(&filter);
                protected.set(true);
                if let Some((page,_)) = pg.borrow().as_ref() { view.load_html(page, Some("about:blank")); }
            } else if let Some(page) = pending.take() {
                (page.done)(false);
            }
        });
    }

    pub fn fallback(&self, p: &crate::preview::Preview, body: &thurn_render::Rendered) {
        let (stack, text) = (p.stack.downgrade(), p.text.downgrade());
        let plain = body.plain_text();
        self.fallback.replace(Some(Box::new(move || {
            if let (Some(stack), Some(text)) = (stack.upgrade(), text.upgrade())
                && stack.visible_child_name().as_deref() == Some("html")
            {
                text.buffer().set_text(&plain);
                stack.set_visible_child_name("text");
            }
        })));
    }

    /// Update the live document without navigating, losing selection or resetting scroll.
    pub fn refresh_theme(&self, bg: gtk::gdk::RGBA) {
        if self.style.borrow().is_some() {
            self.bg.set(bg);
            self.view().set_background_color(&bg);
            self.set_style(Some(crate::theme::theme_css(&self.widget, bg)));
        }
    }

    fn set_style(&self, css: Option<String>) {
        if *self.style.borrow() == css {
            return;
        }
        let manager = self.view().user_content_manager().expect("message content manager");
        if self.style.borrow().is_some() {
            manager.remove_all_style_sheets();
        }
        if let Some(source) = &css {
            manager.add_style_sheet(&webkit6::UserStyleSheet::new(
                source, webkit6::UserContentInjectedFrames::TopFrame, webkit6::UserStyleLevel::Author, &[], &[],
            ));
        }
        self.style.replace(css);
    }
}

/// Create an isolated message view for development checks.
pub fn bare_view() -> webkit6::WebView {
    let (settings, session) = locked_parts();
    web_view(&settings, &session, false)
}

/// Measure scrolling in line heights so wheel sensitivity follows the message font.
fn scroll_by_lines(view: &webkit6::WebView, n: f64) {
    let js = format!(
        "(function(){{var l=parseFloat(getComputedStyle(document.body).lineHeight);if(!l)l=parseFloat(getComputedStyle(document.body).fontSize)*1.3||20;window.scrollBy(0,{n}*l);}})()"
    );
    view.evaluate_javascript(&js, None, None, None::<&gtk::gio::Cancellable>, |r| {
        if let Err(e) = r {
            log::debug!("webkit: scrolling: {e}");
        }
    });
}

const RULES: &str = r#"[
  {"trigger":{"url-filter":".*"},"action":{"type":"block"}},
  {"trigger":{"url-filter":"^data:"},"action":{"type":"ignore-previous-rules"}},
  {"trigger":{"url-filter":"^about:blank$"},"action":{"type":"ignore-previous-rules"}}
]"#;

type Filter = Shared<LocalBoxFuture<'static, Option<webkit6::UserContentFilter>>>;
fn offline_filter() -> Filter {
    thread_local! {
        static FILTER: Filter = async {
            let path = thurn_core::Paths::discover().ok()?.data_dir.join("webkit-filters");
            let store = webkit6::UserContentFilterStore::new(path.to_str()?);
            store.save_future("ThurnOffline", &glib::Bytes::from_static(RULES.as_bytes())).await
                .map_err(|e| log::warn!("WebKit content filter unavailable: {e}")).ok()
        }.boxed_local().shared();
    }
    FILTER.with(Clone::clone)
}

pub async fn protect(view: &webkit6::WebView) -> bool {
    let (Some(filter), Some(manager)) = (offline_filter().await, view.user_content_manager()) else { return false };
    manager.add_filter(&filter);
    true
}

thread_local! {
    static CONTEXT: RefCell<Option<webkit6::WebContext>> = const { RefCell::new(None) };
}

// Release on the GTK thread before WebKit starts tearing down its thread-local run loop.
pub struct Shutdown;
impl Drop for Shutdown {
    fn drop(&mut self) {
        if let Some(g) = crate::GUI.with(|g| g.take()) { g.html.release(); }
        CONTEXT.with(|c| c.take());
    }
}

fn web_view(settings: &webkit6::Settings, session: &webkit6::NetworkSession, inspect_links: bool) -> webkit6::WebView {
    let view = CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let context = slot.get_or_insert_with(|| {
            let context = webkit6::WebContext::new();
            context.set_cache_model(webkit6::CacheModel::DocumentViewer);
            context
        });
        webkit6::WebView::builder().web_context(&*context).settings(settings).network_session(session).build()
    });
    view.connect_decide_policy(move |_, decision, kind| {
        if kind == webkit6::PolicyDecisionType::NavigationAction
            && let Some(mut action) = decision.downcast_ref::<webkit6::NavigationPolicyDecision>().and_then(|d| d.navigation_action())
            && action.navigation_type() == webkit6::NavigationType::Other
            && action.frame_name().is_none()
            && action.request().and_then(|r| r.uri()).as_deref() == Some("about:blank")
        {
            decision.use_();
        } else if inspect_links {
            return false; // The reader handler cancels navigation and inspects explicit clicks.
        } else {
            decision.ignore();
        }
        true
    });
    view
}

/// Create an ephemeral session with an unreachable proxy and page scripts disabled.
fn locked_parts() -> (webkit6::Settings, webkit6::NetworkSession) {
    let settings = webkit6::Settings::new();
    // Disable page scripts while allowing application scripts to read selections, inspect links
    // and scroll.
    settings.set_enable_javascript(true);
    settings.set_enable_javascript_markup(false);
    settings.set_enable_media(false);
    settings.set_enable_webgl(false);
    settings.set_enable_page_cache(false);
    settings.set_auto_load_images(true);  // The sanitizer embeds allowed images as data URLs.
    settings.set_allow_file_access_from_file_urls(false);
    settings.set_enable_developer_extras(false);
    settings.set_enable_smooth_scrolling(SMOOTH.with(Cell::get));
    // Set THURN_WEBKIT_GPU=1 to compare hardware rendering.
    settings.set_hardware_acceleration_policy(if std::env::var_os("THURN_WEBKIT_GPU").is_some_and(|v| v == "1") {
        webkit6::HardwareAccelerationPolicy::Always
    } else {
        webkit6::HardwareAccelerationPolicy::Never
    });

    // An unreachable local proxy blocks requests that survive sanitization.
    let session = webkit6::NetworkSession::new_ephemeral();
    let dead = webkit6::NetworkProxySettings::new(Some("http://127.0.0.1:9"), &[]);
    session.set_proxy_settings(webkit6::NetworkProxyMode::Custom, Some(&dead));
    (settings, session)
}

#[cfg(test)]
#[test]
#[ignore = "requires an isolated GTK display and clipboard"]
fn reader_text_menu() -> anyhow::Result<()> {
    use crate::live::tests::wait;
    use gtk::glib;
    gtk::init()?;
    let _shutdown = Shutdown;
    let html = HtmlView::new(Rc::new(|_, _, _, _| panic!("unexpected link")), Rc::new(|_, _| {}));
    let win = gtk::Window::builder().default_width(500).default_height(350).child(&html.widget).build();
    win.present();
    let view = html.view();
    let ready = Rc::new(Cell::new(false));
    let done = ready.clone();
    html.prepare("<p>Selected <a href='https://example.org'>text</a></p>", None, move |ok| {
        done.set(ok);
        true
    });
    wait(|| ready.get() && view.is_mapped());
    view.grab_focus();
    let open = |selected| {
        let context = if selected { webkit6::HitTestResultContext::SELECTION } else { webkit6::HitTestResultContext::LINK };
        let hit: webkit6::HitTestResult = glib::Object::builder().property("context", context.bits()).build();
        let menu = webkit6::ContextMenu::new();
        menu.append(&webkit6::ContextMenuItem::from_stock_action(webkit6::ContextMenuAction::OpenLink));
        assert!(view.emit_by_name::<bool>("context-menu", &[&menu, &hit]));
        let popup = html.widget.last_child().and_downcast::<gtk::PopoverMenu>().unwrap();
        wait(|| popup.is_mapped());
        let model = popup.menu_model().unwrap();
        assert_eq!(model.n_items(), 4);
        let actions = (0..4).map(|i| model.item_attribute_value(i, "action", None).unwrap().get::<String>().unwrap()).collect::<Vec<_>>();
        let copy = if selected { "reader.copy" } else { "reader.disabled" };
        assert_eq!(actions, ["reader.disabled", copy, "reader.disabled", "reader.select-all"]);
        popup
    };
    let select = open(false);
    select.activate_action("reader.select-all", None)?;
    select.popdown();
    wait(|| select.parent().is_none());
    let main = glib::MainContext::default();
    let text = main.block_on(view.evaluate_javascript_future("getSelection().toString()", None, None))?;
    assert_eq!(text.to_str().trim(), "Selected text");
    let copy = open(true);
    let clipboard = view.clipboard();
    let changed = Rc::new(Cell::new(false));
    let copied = changed.clone();
    clipboard.connect_changed(move |_| copied.set(true));
    copy.activate_action("reader.copy", None)?;
    copy.popdown();
    wait(|| changed.get() && copy.parent().is_none());
    assert_eq!(main.block_on(clipboard.read_text_future())?.unwrap().trim(), "Selected text");

    let editor = crate::richtext::RichEditor::new();
    win.set_child(Some(&editor.view));
    let buf = editor.view.buffer();
    buf.set_text("Draft");
    editor.view.activate_action("selection.select-all", None)?;
    editor.view.activate_action("clipboard.cut", None)?;
    wait(|| buf.char_count() == 0);
    editor.view.activate_action("clipboard.paste", None)?;
    wait(|| buf.char_count() == 5);
    win.close();
    Ok(())
}

// Only count descendants of this isolated test, including sandbox wrappers.
#[cfg(all(test, target_os = "linux"))]
fn page_processes() -> Vec<u32> {
    let mut todo = vec![std::process::id()];
    let mut pages = vec![];
    while let Some(pid) = todo.pop() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { continue };
        for task in tasks.flatten() {
            let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for id in children.split_whitespace().filter_map(|s| s.parse::<u32>().ok()) {
                if std::fs::read_link(format!("/proc/{id}/exe")).is_ok_and(|p| p.ends_with("WebKitWebProcess")) {
                    pages.push(id);
                } else {
                    todo.push(id);
                }
            }
        }
    }
    pages
}

#[test]
#[ignore = "requires GTK, WebKit and a disposable THURN_HOME"]
fn offline_navigation_and_crash_recovery() -> anyhow::Result<()> {
    use crate::live::tests::wait;
    gtk::init()?;
    let _shutdown = Shutdown;
    let recorder = std::net::TcpListener::bind("127.0.0.1:0")?;
    recorder.set_nonblocking(true)?;
    let url = format!("http://{}", recorder.local_addr()?);
    let raw = format!(r#"<style>@import "{url}/import";p{{background:u\72l({url}/css)}}</style>
        <img src="{url}/pixel"><p style='background:image-set("{url}/set" 1x)'>visible</p>
        <a id="data" href="data:text/html,unexpected">data</a>
        <a id="http" href="{url}/link">link</a>"#);
    let links = Rc::new(RefCell::new(vec![]));
    let captured = links.clone();
    let html = HtmlView::new(Rc::new(move |url,_,_,_| captured.borrow_mut().push(url.to_string())), Rc::new(|_,_|{}));
    let window = gtk::Window::builder().child(&html.widget).default_width(480).default_height(320).build();
    window.present();
    let view = html.view();
    let ctx = glib::MainContext::default();
    let js = |script: &str| ctx.block_on(view.evaluate_javascript_future(script,None,None)).unwrap().to_str().to_string();
    let load = |page: &str| {
        let ready = Rc::new(Cell::new(None));
        let done = ready.clone();
        html.prepare(page, None, move |ok| { done.set(Some(ok)); true });
        wait(|| ready.get().is_some());
        assert_eq!(ready.get(), Some(true));
    };
    // Disable the proxy in this isolated fixture so the native filter is independently tested.
    let session = &html.parts.as_ref().unwrap().1;
    session.set_proxy_settings(webkit6::NetworkProxyMode::NoProxy, None);
    load(&raw);
    ctx.block_on(glib::timeout_future(std::time::Duration::from_millis(250)));
    assert_eq!(recorder.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    // WebKit may speculatively connect before delivering a click policy decision.
    // Exercise the complete reader policy, including the proxy, for activation.
    let proxy = webkit6::NetworkProxySettings::new(Some("http://127.0.0.1:9"), &[]);
    session.set_proxy_settings(webkit6::NetworkProxyMode::Custom, Some(&proxy));
    for anchor in ["data", "http"] {
        js(&format!("document.getElementById('{anchor}').click()"));
        ctx.block_on(glib::timeout_future(std::time::Duration::from_millis(150)));
        assert_eq!(js("location.href"), "about:blank");
    }
    assert_eq!(&*links.borrow(), &[format!("{url}/link")]);
    let recovered = Rc::new(Cell::new(false));
    let called = recovered.clone();
    html.fallback.replace(Some(Box::new(move || called.set(true))));
    #[cfg(target_os = "linux")]
    let crash = || {
        let pages = page_processes();
        assert_eq!(pages.len(), 1, "{pages:?}");
        assert!(std::process::Command::new("kill").args(["-KILL", &pages[0].to_string()]).status().unwrap().success());
    };
    #[cfg(not(target_os = "linux"))]
    let crash = || view.emit_by_name::<()>("web-process-terminated", &[&webkit6::WebProcessTerminationReason::Crashed]);
    crash();
    wait(|| html.crashes.get() == 1 && !view.is_loading());
    assert!(!recovered.get());
    crash();
    wait(|| recovered.get());
    assert!(html.page.borrow().is_none());
    load("<p>next</p>");
    assert_eq!(html.crashes.get(),0);
    assert!(js("document.body.innerText").contains("next"));
    #[cfg(target_os = "linux")]
    assert_eq!(page_processes().len(), 1);
    assert_eq!(recorder.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    session.set_proxy_settings(webkit6::NetworkProxyMode::NoProxy, None);
    load(&thurn_render::browser::for_viewer(&raw, &[]));
    ctx.block_on(glib::timeout_future(std::time::Duration::from_millis(250)));
    load(&thurn_render::browser::for_clean(&raw, &[], ""));
    let editor = crate::richtext::RichEditor::new();
    editor.load_html(&format!("<title>hidden</title>{raw}&#x41;&#66;"), &[]);
    let buf = editor.view.buffer();
    let shown = buf.text(&buf.start_iter(), &buf.end_iter(), false);
    assert!(shown.contains("AB") && !shown.contains("hidden") && !shown.contains("@import"), "{shown}");
    ctx.block_on(glib::timeout_future(std::time::Duration::from_secs(2)));
    let mut requests = vec![];
    while let Ok((mut socket,_)) = recorder.accept() {
        use std::io::Read;
        socket.set_read_timeout(Some(std::time::Duration::from_millis(200)))?;
        let mut buf = [0;1024];
        let n = socket.read(&mut buf).unwrap_or_default();
        requests.push(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    assert!(requests.is_empty(), "{requests:?}");
    // Positive control on the same session, without the content filter or CSP.
    let control = web_view(&locked_parts().0, session, false);
    control.load_html(&format!(r#"<img src="{url}/control">"#), Some("about:blank"));
    wait(|| recorder.accept().is_ok());
    control.stop_loading();
    window.destroy();
    drop((control, view, html, window));
    #[cfg(target_os = "linux")]
    wait(|| page_processes().is_empty());
    Ok(())
}

#[test]
#[ignore = "requires GTK, WebKit and a disposable THURN_HOME"]
#[allow(deprecated)]
fn print_releases_window() -> anyhow::Result<()> {
    use crate::live::tests::wait;
    gtk::init()?;
    let _shutdown = Shutdown;
    let parent = gtk::Window::new();
    parent.present();
    let path = thurn_core::Paths::discover()?.data_dir.join("test.pdf");
    std::fs::create_dir_all(path.parent().unwrap())?;
    let recorder = std::net::TcpListener::bind("127.0.0.1:0")?;
    recorder.set_nonblocking(true)?;
    let page = format!(r#"<p>paper</p><img src="http://{}/pixel">"#, recorder.local_addr()?);
    for i in 0..=20 {
        let pdf = i == 0;
        let (settings, session) = locked_parts();
        session.set_proxy_settings(webkit6::NetworkProxyMode::NoProxy, None);
        let view = web_view(&settings, &session, false);
        assert!(glib::MainContext::default().block_on(protect(&view)));
        if !pdf {
            glib::timeout_add_local(std::time::Duration::from_millis(50), || {
                for w in gtk::Window::list_toplevels() {
                    if let Ok(d) = w.downcast::<gtk::Dialog>() && d.is_visible() {
                        d.response(gtk::ResponseType::Cancel);
                        return glib::ControlFlow::Break;
                    }
                }
                glib::ControlFlow::Continue
            });
        }
        HtmlView::print_ready(&view, &page, &parent, pdf.then(|| path.clone()));
        let holder = view.parent().unwrap().downgrade();
        let weak = view.downgrade();
        drop(view);
        wait(|| holder.upgrade().is_none() && weak.upgrade().is_none());
        assert_eq!(recorder.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        if pdf { assert!(std::fs::read(&path)?.starts_with(b"%PDF")); }
        drop(session);
        #[cfg(target_os = "linux")]
        wait(|| page_processes().is_empty());
    }
    parent.destroy();
    Ok(())
}
