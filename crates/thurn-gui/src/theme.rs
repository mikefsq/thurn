//! Follow GTK settings and Plasma's live Breeze palette.
#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

pub(super) const MIN_PT: i32 = 9;
pub(super) const MAX_PT: i32 = 24;

// Read the desktop font before applying any window CSS.
pub(super) fn font_points() -> i32 {
    if gtk::is_initialized_main_thread()
        && let Some(name) = gtk::Settings::default().and_then(|s| s.gtk_font_name())
    {
        let size = gtk::pango::FontDescription::from_string(&name).size() / gtk::pango::SCALE;
        if size > 0 {
            return size;
        }
    }
    12
}

pub(super) fn application_style() -> gtk::CssProvider {
    let provider = gtk::CssProvider::new();
    load_style(&provider);
    provider
}

fn load_style(provider: &gtk::CssProvider) {
    // Breeze's scrollbar thumb has 18px of negative cross-axis margins and
    // 10px of border. Its 6px minimum therefore measures as -2px in GTK.
    let breeze_scrollbars = if gtk::Settings::default().and_then(|s| s.gtk_theme_name())
        .is_some_and(|name| name.to_ascii_lowercase().starts_with("breeze")) {
        "scrollbar.vertical slider { min-width: 8px; } scrollbar.horizontal slider { min-height: 8px; }"
    } else { "" };
    // Reserve space for the expanded thumb even when it fades. In the folder
    // tree inset only the counts so row highlights extend to the pane edge.
    let overlay_space = if gtk::Settings::default().is_some_and(|s| s.is_gtk_overlay_scrolling()) {
        ".folders .count:dir(ltr), columnview.messages:dir(ltr) { margin-right: 16px; }
         .folders .count:dir(rtl), columnview.messages:dir(rtl) { margin-left: 16px; }"
    } else { "" };
    provider.load_from_string(&format!("{CSS}{TASK_CSS}{breeze_scrollbars}{overlay_space}{}{}", folders::ROLE_CSS, sidebar::CSS));
}

impl Gui {
    pub(super) fn watch_theme(&self, provider: gtk::CssProvider) {
        let settings = self.window.settings();
        let weak = self.weak.clone();
        let id = settings.connect_notify_local(None, move |_, prop| {
            match prop.name() {
                "gtk-theme-name" | "gtk-overlay-scrolling" => load_style(&provider),
                "gtk-application-prefer-dark-theme" | "gtk-interface-color-scheme" | "gtk-font-name" => {}
                _ => return,
            }
            if let Some(gui) = weak.upgrade() {
                if prop.name() == "gtk-font-name" { gui.apply_text_sizes(); }
                gui.theme_changed();
            }
        });
        let id = Cell::new(Some(id));
        self.window.connect_destroy(move |_| {
            if let Some(id) = id.take() {
                settings.disconnect(id);
            }
        });
        self.watch_palette(&glib::user_config_dir().join("gtk-4.0"));
        #[cfg(feature = "blitz")]
        {
            let weak = self.weak.clone();
            self.preview.root.connect_map(move |_| {
                if let Some(gui) = weak.upgrade() {
                    gui.theme_changed();
                }
            });
        }
    }

    // Plasma can change colors.css without changing the theme name. GTK loads
    // the import in gtk.css at startup, so follow replacements of the palette.
    pub(super) fn watch_palette(&self, dir: &std::path::Path) {
        let css = dir.join("gtk.css");
        if !std::fs::read_to_string(&css).is_ok_and(|s| s.contains("colors.css")) {
            return;
        }
        let file = gio::File::for_path(dir.join("colors.css"));
        let Ok(monitor) = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else { return };
        let palette = gtk::CssProvider::new();
        let display = gtk::prelude::WidgetExt::display(&self.window);
        gtk::style_context_add_provider_for_display(&display, &palette, gtk::STYLE_PROVIDER_PRIORITY_USER);
        let weak = self.weak.clone();
        let style = palette.clone();
        monitor.connect_changed(move |_, _, _, event| {
            if event == gio::FileMonitorEvent::ChangesDoneHint && let Some(gui) = weak.upgrade() {
                style.load_from_path(&css);
                gui.theme_changed();
            }
        });
        self.window.connect_destroy(move |_| {
            monitor.cancel();
            gtk::style_context_remove_provider_for_display(&display, &palette);
        });
    }

    fn theme_changed(&self) {
        #[cfg(feature = "blitz")]
        {
            // A settings notification precedes GTK's redraw. Sample after the
            // transition, falling back to named colors for hidden panes.
            self.pane_bg.set(None);
            if let Some(timer) = self.theme_timer.take() {
                timer.remove();
            }
            let weak = self.weak.clone();
            let timer = glib::timeout_add_local_once(Duration::from_millis(250), move || {
                let Some(gui) = weak.upgrade() else { return };
                gui.theme_timer.take();
                gui.pane_bg.set(gui.measure_pane_color());
                let bg = gui.pane_color(&gui.preview);
                gui.html.refresh_theme(bg);
                for window in gui.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                    window.pane().html.refresh_theme(bg);
                }
            });
            self.theme_timer.set(Some(timer));
        }
    }
}

#[cfg(feature = "blitz")]
impl Gui {
    /// Fall back to theme colors until the pane has been measured.
    pub(super) fn pane_color(&self, p: &preview::Preview) -> gdk::RGBA {
        if let Some(c) = self.pane_bg.get() {
            return c;
        }
        #[allow(deprecated)]
        let ctx = p.root.style_context();
        #[allow(deprecated)]
        let c = ["theme_bg_color", "window_bg_color", "theme_base_color"].iter().find_map(|n| ctx.lookup_color(n));
        c.map(|c| gdk::RGBA::new(c.red(), c.green(), c.blue(), 1.0)).unwrap_or(gdk::RGBA::new(0.22, 0.24, 0.29, 1.0))
    }

    /// Sample the rendered pane because named theme colors can differ from its actual background.
    fn measure_pane_color(&self) -> Option<gdk::RGBA> {
        let w = &self.preview.root;
        if !self.window.is_mapped() || w.width() < 8 || w.height() < 8 {
            return None;
        }
        // Sample an unpainted corner of the whole window because the pane may inherit its
        // background.
        let at = w.compute_point(&self.window, &gtk::graphene::Point::new(2.0, 2.0))?;
        let paintable = gtk::WidgetPaintable::new(Some(&self.window));
        let snap = gtk::Snapshot::new();
        paintable.snapshot(&snap, self.window.width() as f64, self.window.height() as f64);
        let node = snap.to_node()?;
        let renderer = self.window.native()?.renderer()?;
        let tex = renderer.render_texture(&node, Some(&gtk::graphene::Rect::new(at.x(), at.y(), 2.0, 2.0)));
        let mut px = [0u8; 16];
        tex.download(&mut px, 8);
        // Read the premultiplied BGRA pixel layout supplied by GDK.
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        (a > 200).then(|| gdk::RGBA::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0))
    }
}

#[cfg(feature = "blitz")]
fn readable(fg: gdk::RGBA, bg: gdk::RGBA) -> gdk::RGBA {
    let rgb = |c: gdk::RGBA| [c.red(), c.green(), c.blue()].map(|v| (v * 255.).round() as u8);
    let [r, g, b] = crate::blitz::readable(rgb(fg), rgb(bg)).map(|c| f32::from(c) / 255.);
    gdk::RGBA::new(r, g, b, 1.)
}

#[cfg(feature = "blitz")]
pub(super) fn link_color(widget: &impl IsA<gtk::Widget>, bg: gtk::gdk::RGBA) -> gtk::gdk::RGBA {
    #[allow(deprecated)]
    let link = widget.style_context().lookup_color("theme_selected_bg_color").unwrap_or(gtk::gdk::RGBA::new(0.2, 0.5, 0.9, 1.0));
    readable(link, bg)
}

#[cfg(feature = "blitz")]
/// Translate the GTK theme into CSS for Clean view.
pub(super) fn theme_css(widget: &impl IsA<gtk::Widget>, bg: gtk::gdk::RGBA) -> String {
    let fg = readable(widget.color(), bg);
    let link = link_color(widget, bg);
    let font = gtk::Settings::default().and_then(|s| s.gtk_font_name()).map(|f| gtk::pango::FontDescription::from_string(&f));
    let family = font.as_ref().and_then(|f| f.family()).map(|f| f.replace('"', "")).unwrap_or_else(|| "sans-serif".into());
    let size = font.as_ref().map(|f| f.size() / gtk::pango::SCALE).filter(|s| *s > 0).unwrap_or(10);
    format!("html,body{{background:{bg}}}body{{color:{fg};font-family:\"{family}\",sans-serif;font-size:{size}pt}}a{{color:{link}}}blockquote{{border-color:{link}}}")
}

const TASK_CSS: &str = r#"
.task-outline > row { padding: 0; }
.task-insertion { background-color: currentColor; min-height: 3px; }
.task-destination { outline: 2px solid currentColor; outline-offset: -2px; background-color: alpha(currentColor, 0.14); }
.project-progress progressbar.horizontal trough { min-width: 54px; }
.task-outline progressbar { min-width: 54px; }
.task-outline row:not(:selected) .error { color: #d54a42; }
.task-complete check { border-radius: 50%; }
button.task-control { padding: 2px 4px; min-width: 14px; min-height: 16px; }
button.task-day { padding: 1px; min-width: 19px; min-height: 21px; border-radius: 5px; }
button.task-today { font-weight: bold; outline: 1px solid currentColor; outline-offset: -2px; }
button.task-marked { box-shadow: inset 0 -2px alpha(currentColor, 0.65); }
button.task-day:drop(active) { outline: 2px solid currentColor; outline-offset: -2px; }
button.task-tag { padding: 0 5px; min-height: 16px; min-width: 0; background-color: alpha(currentColor, 0.08); border-radius: 5px; }
button.task-tag:hover { background-color: alpha(currentColor, 0.16); }
"#;
