//! Display sanitized HTML offline in WebKit. Link activation reports the destination for inspection.

use gtk::prelude::*;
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

/// Message pane that reuses a WebKit view across page loads.
pub struct HtmlView {
    /// Stable GTK container for the embedded view.
    pub widget: gtk::Box,
    pending: Rc<RefCell<Option<PendingPage>>>,
    current: RefCell<Option<webkit6::WebView>>,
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
        let view = web_view(settings, session);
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
                    let mouse = action.as_mut().is_some_and(|a| a.mouse_button() != 0);
                    let uri = action.and_then(|mut a| a.request()).and_then(|r| r.uri()).map(|u| u.to_string()).unwrap_or_default();
                    if uri.starts_with("about:") || uri.starts_with("data:") {
                        decision.use_();
                    } else {
                        decision.ignore();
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
        view.connect_web_process_terminated(move |v, reason| {
            log::warn!("WebKit's page process ended ({reason:?}); showing the message again");
            if let Some((html, clean)) = pg.borrow().clone() {
                v.set_background_color(&if clean { bg.get() } else { gtk::gdk::RGBA::WHITE });
                v.load_html(&html, Some("about:blank"));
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
        view.connect_load_changed(move |view, ev| {
            log::debug!("webkit: load {ev:?}");
            // Cancelling an older navigation can emit Finished before the
            // replacement starts. Never publish its successor on that signal.
            if ev == webkit6::LoadEvent::Started {
                if let Some(page) = pending.borrow_mut().as_mut() {
                    page.started = true;
                }
            } else if ev == webkit6::LoadEvent::Finished {
                let page = pending.borrow_mut().take_if(|p| p.started);
                if let Some(page) = page {
                    if page.failed {
                        (page.done)(false);
                    } else {
                        // A window may be closed as soon as the load finishes.
                        // Only request animation frames from a mapped WebView.
                        let page = Cell::new(Some(page));
                        view.add_tick_callback(move |view, _| {
                            if let Some(page) = page.take() {
                                Self::after_render(view, page);
                            }
                            gtk::glib::ControlFlow::Break
                        });
                    }
                }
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
        let (settings, session) = locked_parts();
        let view = web_view(&settings, &session);
        // WebKit needs a window to lay out the print page.
        let holder = gtk::Window::new();
        holder.set_child(Some(&view));
        holder.set_default_size(800, 1000);
        let parent = parent.clone();
        let keep = std::cell::RefCell::new(Some(holder));
        view.connect_load_changed(move |v, ev| {
            if ev != webkit6::LoadEvent::Finished {
                return;
            }
            let op = webkit6::PrintOperation::new(v);
            let holder = keep.borrow_mut().take();
            op.connect_finished(move |_| {
                if let Some(h) = &holder {
                    h.destroy();
                }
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
                    op.run_dialog(Some(&parent));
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

    fn after_render(view: &webkit6::WebView, page: PendingPage) {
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
            if !matches!(result, Ok(Ok(_))) {
                // A stalled renderer must not leave the previous message on screen.
                (page.done)(false);
                return;
            }
            let done = Cell::new(Some(page.done));
            let painted = Cell::new(false);
            view.add_tick_callback(move |view, _| {
                if !painted.replace(true) {
                    view.queue_draw();
                    return gtk::glib::ControlFlow::Continue;
                }
                if let Some(done) = done.take() {
                    done(true);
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
        view.load_html(page, Some("about:blank"));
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
    web_view(&settings, &session)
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

fn web_view(settings: &webkit6::Settings, session: &webkit6::NetworkSession) -> webkit6::WebView {
    // WebKit must release its context on the thread that initialized GTK.
    // The process-wide default is finalized at exit, possibly on another thread.
    thread_local! {
        static CONTEXT: webkit6::WebContext = {
            let context = webkit6::WebContext::new();
            context.set_cache_model(webkit6::CacheModel::DocumentViewer);
            context
        };
    }
    CONTEXT.with(|context| webkit6::WebView::builder()
        .web_context(context).settings(settings).network_session(session).build())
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
