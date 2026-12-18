//! Shared GTK geometry for native child views on Windows and macOS.
use gtk::{gdk, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

pub struct Visible {
    pub rect: gtk::graphene::Rect,
    pub transform: (f64, f64),
    pub surface: gdk::Surface,
}

pub fn visible(widget: &gtk::Box) -> Option<Visible> {
    if !widget.is_mapped() { return None; }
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
    Some(Visible { rect, transform: native.surface_transform(), surface: native.surface()? })
}

struct Paint(gdk::FrameClock, Option<glib::SignalHandlerId>);
impl Drop for Paint {
    fn drop(&mut self) {
        if let Some(id) = self.1.take() { self.0.disconnect(id); }
    }
}

// Listen to frames already being painted. A tick callback would force idle redraws.
pub fn track<R: 'static>(widget: &gtk::Box, reader: &Rc<R>, position: fn(&R, &gtk::Box), hide: fn(&R)) {
    let paint = Rc::new(RefCell::new(None));
    let active = paint.clone();
    let weak = Rc::downgrade(reader);
    widget.connect_map(move |w| {
        let Some(reader) = weak.upgrade() else { return };
        if let Some(clock) = w.frame_clock() {
            let (r, widget) = (weak.clone(), w.downgrade());
            let id = clock.connect_after_paint(move |_| {
                if let (Some(r), Some(w)) = (r.upgrade(), widget.upgrade()) {
                    position(&r, &w);
                }
            });
            active.replace(Some(Paint(clock, Some(id))));
        }
        position(&reader, w);
    });
    let weak = Rc::downgrade(reader);
    widget.connect_unmap(move |_| {
        paint.take();
        if let Some(r) = weak.upgrade() { hide(&r); }
    });
}

#[test]
#[ignore = "requires isolated GTK"]
fn half_scrolled_view_clips_the_native_child() {
    use crate::live::tests::wait;
    gtk::init().unwrap();
    let child = gtk::Box::builder().height_request(240).build();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&child);
    column.append(&gtk::Box::builder().height_request(360).build());
    let scroller = gtk::ScrolledWindow::builder().child(&column).build();
    let win = gtk::Window::builder().default_height(280).default_width(360).child(&scroller).build();
    win.present();
    wait(|| visible(&child).is_some_and(|v| v.rect.height() >= 239.));
    scroller.vadjustment().set_value(120.);
    wait(|| visible(&child).is_some_and(|v| (v.rect.height()-120.).abs() < 2.));
    scroller.vadjustment().set_value(260.);
    wait(|| visible(&child).is_none());
    win.close();
}
