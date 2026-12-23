//! Native buttons with a painted glyph: no label, image, or icon-theme lookup.
//! GtkButton still supplies focus, keyboard activation, pointer arbitration and AT actions.
use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
use std::cell::Cell;

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Glyph {
    #[default]
    Empty,
    Flag(Option<gdk::RGBA>),
    Expander(bool),
}

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct GlyphButton {
        pub(super) glyph: Cell<Glyph>,
    }
    #[glib::object_subclass]
    impl ObjectSubclass for GlyphButton {
        const NAME: &'static str = "ThurnMessageGlyph";
        type Type = super::GlyphButton;
        type ParentType = gtk::Button;
    }
    impl ObjectImpl for GlyphButton {}
    impl ButtonImpl for GlyphButton {}
    impl WidgetImpl for GlyphButton {
        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let size = self.obj().glyph_size();
            let size = if orientation == gtk::Orientation::Horizontal { size + 4 } else { size };
            (size, size, -1, -1)
        }
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.parent_snapshot(snapshot);
            let obj = self.obj();
            let glyph = self.glyph.get();
            if glyph == Glyph::Empty { return; }
            let cr = snapshot.append_cairo(&gtk::graphene::Rect::new(0., 0., obj.width() as f32, obj.height() as f32));
            cr.translate(f64::from(obj.width()) / 2., f64::from(obj.height()) / 2.);
            let scale = f64::from(obj.glyph_size()) / 18.;
            cr.scale(scale, scale);
            cr.set_source_color(&obj.color());
            match glyph {
                Glyph::Empty => {},
                Glyph::Expander(open) => {
                    if open { cr.rotate(std::f64::consts::FRAC_PI_2); }
                    else if obj.direction() == gtk::TextDirection::Rtl { cr.scale(-1., 1.); }
                    cr.move_to(-2., -4.);
                    cr.line_to(2., 0.);
                    cr.line_to(-2., 4.);
                    cr.set_line_width(1.7);
                    cr.set_line_cap(gtk::cairo::LineCap::Round);
                    cr.set_line_join(gtk::cairo::LineJoin::Round);
                    let _ = cr.stroke();
                },
                Glyph::Flag(color) => {
                    cr.move_to(-4., 6.);
                    cr.line_to(-4., -6.);
                    cr.line_to(5., -6.);
                    cr.line_to(2., -2.);
                    cr.line_to(5., 1.);
                    cr.line_to(-4., 1.);
                    if let Some(color) = color {
                        cr.set_source_color(&color);
                        let _ = cr.fill_preserve();
                    }
                    cr.set_line_width(1.4);
                    let _ = cr.stroke();
                    // A light edge keeps colored flags distinct on selected rows.
                    if color.is_some() && obj.state_flags().contains(gtk::StateFlags::SELECTED) {
                        cr.move_to(-5., 6.);
                        cr.line_to(-5., -7.);
                        cr.line_to(5., -7.);
                        cr.set_source_rgba(1., 1., 1., 0.8);
                        cr.set_line_width(0.8);
                        let _ = cr.stroke();
                    }
                },
            }
        }
    }
}

glib::wrapper! {
    pub struct GlyphButton(ObjectSubclass<imp::GlyphButton>)
        @extends gtk::Button, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Actionable;
}

impl GlyphButton {
    pub(super) fn new(class: &str) -> Self {
        let button: Self = glib::Object::new();
        // GtkButton's bin layout measures its child. This button has no child;
        // use our font-scaled measure implementation instead.
        button.set_layout_manager(None::<gtk::LayoutManager>);
        button.add_css_class("flat");
        button.add_css_class("message-glyph");
        button.add_css_class(class);
        button
    }

    fn glyph_size(&self) -> i32 {
        // Follow the UI font (including accessibility font scaling), without
        // keeping a PangoLayout or looking up an icon for every recycled cell.
        (self.pango_context().metrics(None, None).height() / gtk::pango::SCALE).max(18)
    }

    pub(super) fn set_glyph(&self, glyph: Glyph) {
        if self.imp().glyph.replace(glyph) != glyph { self.queue_draw(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list::{MessageList, PreparedRows, RowObject};
    use std::{collections::HashMap, time::{Duration, Instant}};

    fn find(widget: &gtk::Widget, class: &str) -> Option<gtk::Button> {
        if widget.has_css_class(class) { return widget.clone().downcast().ok(); }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(found) = find(&widget, class) { return Some(found); }
            child = widget.next_sibling();
        }
        None
    }

    fn settle(ready: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(3);
        while !ready() {
            assert!(Instant::now() < until, "button activation did not complete");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn native_buttons_keep_accessibility_and_thread_actions() {
        gtk::init().unwrap();
        gtk::style_context_add_provider_for_display(
            &gdk::Display::default().unwrap(), &crate::application_style(), gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let list = MessageList::new();
        for (name, column) in &list.columns {
            column.set_visible(matches!(*name, "subject" | "flag"));
        }
        let mut a = crate::list::tests::row(1);
        a.message_id = Some("parent".into());
        a.subject = "A conversation".into();
        let mut b = crate::list::tests::row(2);
        b.refs = "parent".into();
        b.subject = "Re: A conversation".into();
        list.install(PreparedRows::build(vec![b, a], true, None, &HashMap::new()), &[]).discard();
        let pane = list.scroller();
        let window = gtk::Window::builder().child(&pane).default_width(600).default_height(300).build();
        window.present();
        crate::list::tests::wait_for_layout(&list.view, || list.view.width() > 0);
        let view = list.view.upcast_ref();
        let arrow = find(view, "thread-arrow").unwrap();
        let flag = find(view, "message-flag").unwrap();
        for button in [&arrow, &flag] {
            assert!(button.first_child().is_none(), "glyph buttons need no child widgets");
            assert!(gtk::test_accessible_has_role(button, gtk::AccessibleRole::Button));
            assert!(gtk::test_accessible_has_property(button, gtk::AccessibleProperty::Label));
            assert!(button.is_sensitive());
            assert!(button.grab_focus());
            assert!(button.height() >= 18);
        }
        assert!(arrow.tooltip_text().unwrap().starts_with("Expand"));
        assert!(gtk::test_accessible_has_state(&arrow, gtk::AccessibleState::Expanded));
        // Widget activation is the action used by GTK key bindings and assistive technology.
        assert!(arrow.activate());
        settle(|| list.selection.n_items() > 1);
        assert!(arrow.tooltip_text().unwrap().starts_with("Collapse"));
        arrow.emit_clicked();
        settle(|| list.selection.n_items() == 1);
        assert!(arrow.tooltip_text().unwrap().starts_with("Expand"));
        let row = list.selection.item(0).unwrap().downcast::<RowObject>().unwrap();
        let mut item = (*row.item().unwrap()).clone();
        item.row.flags |= thurn_store::store::FLAGGED;
        row.update(item.clone());
        assert!(flag.has_css_class("marked"));
        assert!(flag.tooltip_text().unwrap().starts_with("Remove"));
        item.row.flags &= !thurn_store::store::FLAGGED;
        item.count = 1;
        row.update(item);
        assert!(!flag.has_css_class("marked"));
        assert_eq!(flag.tooltip_text().as_deref(), Some("Flag message"));
        assert!(!arrow.is_sensitive());
        assert!(!arrow.is_focusable());
        assert!(arrow.tooltip_text().is_none());
        assert!(gtk::test_accessible_has_state(&arrow, gtk::AccessibleState::Hidden));
        window.close();
    }
}
