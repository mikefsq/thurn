mod hints;
pub(crate) mod tree;
mod editor;
#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

impl Gui {
    pub(super) fn update_searches(self: &Rc<Self>, cfg: Config) {
        {
            let mut current = self.cfg.borrow_mut();
            let current = Arc::make_mut(&mut current);
            current.searches = cfg.searches;
            current.search_folders = cfg.search_folders;
        }
        self.rebuild_sidebar();
        self.fill_saved_searches();
    }
    /// Multiply the current zoom by the requested factor. Zero restores the theme size.
    pub(crate) fn zoom_by(&self, by: f64) {
        let z = if by == 0.0 { 1.0 } else { (self.zoom.get() * by).clamp(0.5, 3.0) };
        self.zoom.set(z);
        self.apply_zoom();
        self.set_status(&format!("text size {:.0}%", z * 100.0), false);
        self.save_state();
    }

    pub(super) fn apply_zoom(&self) {
        self.apply_text_sizes();
        #[cfg(feature = "blitz")]
        self.html.set_zoom(self.zoom.get());
    }

    pub(super) fn fit_text_readers(&self) {
        let width = self.cfg().view.reading_width;
        crate::display::fit_reader(&self.preview.text, width);
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
            crate::display::fit_reader(&w.pane().p.text, width);
        }
    }

    pub(super) fn apply_text_sizes(&self) {
        let zoom = (self.zoom.get() * 100.0).round_ties_even();
        // Leave the desktop font untouched until the user chooses a size.
        // Reader zoom always follows the theme font, independent of that choice.
        let (interface, reader) = if let Some(points) = self.interface_points.get() {
            let body = f64::from(theme::font_points()) * zoom / 100.0;
            (format!("window {{ font-size: {points}pt; }}"), format!("{body}pt"))
        } else {
            (String::new(), format!("{zoom}%"))
        };
        self.zoom_css.load_from_string(&format!(
            "{interface}\ntextview.body, .conversation textview {{ font-size: {reader}; }}"
        ));
        // GTK applies font changes during the next frame. Queue the width
        // calculation from that frame so Pango sees the new font.
        let weak = self.weak.clone();
        self.list.view.add_tick_callback(move |_, _| {
            if let Some(g) = weak.upgrade() {
                g.list.refit();
                g.fit_text_readers();
            }
            glib::ControlFlow::Break
        });
    }
}

impl Gui {
    /// The ★ menu: each saved search (click: search it; ✕: forget it), and
    /// Save This Search….
    pub(crate) fn fill_saved_searches(self: &Rc<Self>) {
        let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
        b.set_margin_start(4);
        b.set_margin_end(4);
        b.set_margin_top(4);
        b.set_margin_bottom(4);
        let cfg = self.cfg();
        let searches = &cfg.searches;
        if searches.is_empty() {
            b.append(&gtk::Label::builder().label("No saved searches yet.").xalign(0.0).css_classes(["dim"]).build());
        }
        for s in searches {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            let label = s.folder.as_ref().map_or_else(|| s.name.clone(), |folder| format!("{folder} › {}", s.name));
            let go = gtk::Button::builder().label(&label).tooltip_text(&s.query).hexpand(true).css_classes(["flat"]).build();
            if let Some(l) = go.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            let (g, name) = (Rc::downgrade(self), s.name.clone());
            go.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.saved_btn.popdown();
                    g.open_search(&name);
                }
            });
            let rm = gtk::Button::builder().label("✕").tooltip_text("Forget this search").css_classes(["flat"]).build();
            let (g, name) = (Rc::downgrade(self), s.name.clone());
            rm.connect_clicked(move |_| {
                let Some(g) = g.upgrade() else { return };
                g.forget_search(&name);
            });
            row.append(&go);
            row.append(&rm);
            b.append(&row);
        }
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let save = gtk::Button::builder().label("Save This Search…").css_classes(["flat"]).build();
        let g = Rc::downgrade(self);
        save.connect_clicked(move |_| {
            let Some(g) = g.upgrade() else { return };
            g.saved_btn.popdown();
            g.new_saved_search();
        });
        b.append(&save);
        self.saved_btn.set_popover(Some(&gtk::Popover::builder().child(&b).build()));
    }
}
