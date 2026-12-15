//! Follow GTK settings and Plasma's live Breeze palette.
use super::*;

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
    provider.load_from_string(&format!("{CSS}{breeze_scrollbars}{}", folders::ROLE_CSS));
}

impl Gui {
    pub(super) fn watch_theme(&self, provider: gtk::CssProvider) {
        let settings = self.window.settings();
        let weak = self.weak.clone();
        let id = settings.connect_notify_local(None, move |_, prop| {
            match prop.name() {
                "gtk-theme-name" => load_style(&provider),
                "gtk-application-prefer-dark-theme" | "gtk-interface-color-scheme" | "gtk-font-name" => {}
                _ => return,
            }
            if let Some(gui) = weak.upgrade() {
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
        #[cfg(feature = "webkit")]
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
        #[cfg(feature = "webkit")]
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
                for window in gui.message_windows.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                    window.pane().html.refresh_theme(bg);
                }
            });
            self.theme_timer.set(Some(timer));
        }
    }
}

#[cfg(feature = "webkit")]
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
