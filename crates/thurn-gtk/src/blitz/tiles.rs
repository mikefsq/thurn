//! Keep the visible page and its neighbors in GTK. The layout viewport in
//! Blitz stays the same size, even when painting beyond the visible area.
//! Opaque RGB frames save a quarter of the pixel storage without reducing
//! lookahead or increasing the number of paints during scrolling.
use thurn_blitz::{Area, Tiles};
use gtk::{gdk, glib, graphene::Rect, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct Canvas {
        pub(super) tiles: RefCell<Tiles<gdk::MemoryTexture>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Canvas {
        const NAME: &'static str = "ThurnBlitzCanvas";
        type Type = super::Canvas;
        type ParentType = gtk::Widget;
    }
    impl ObjectImpl for Canvas {}
    impl WidgetImpl for Canvas {
        fn snapshot(&self, snap: &gtk::Snapshot) {
            let tiles = self.tiles.borrow();
            for (a, texture) in &tiles.frames {
                let rect = Rect::new(a.x as f32, a.y as f32, a.width as f32, a.height as f32);
                let partial = a.y == 0 && tiles.anchor != 0;
                if partial {
                    snap.push_clip(&Rect::new(rect.x(), 0., rect.width(), tiles.anchor as f32));
                }
                // The worker has already composited transparency over white.
                snap.append_texture(texture, &rect);
                if partial {
                    snap.pop();
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct Canvas(ObjectSubclass<imp::Canvas>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Canvas {
    pub(super) fn new() -> Self {
        let canvas: Self = glib::Object::new();
        canvas.set_overflow(gtk::Overflow::Hidden);
        canvas
    }
    pub fn clear(&self) {
        self.imp().tiles.replace(Tiles::default());
        self.queue_draw();
    }
    pub fn next(&self, view: Area) -> Option<Area> {
        self.imp().tiles.borrow().next(view)
    }
    pub fn put(
        &self,
        area: Area,
        frame: gdk::MemoryTexture,
        extent: (u32, u32),
        reset: bool,
        view: Area,
        fixed: bool,
    ) {
        {
            let mut tiles = self.imp().tiles.borrow_mut();
            tiles.fixed = fixed;
            tiles.put(area, frame, extent, reset || fixed, view);
        }
        self.set_size_request(extent.0 as i32, extent.1 as i32);
        self.queue_draw();
    }
    #[cfg(test)]
    pub fn corner(&self) -> Option<[u8; 4]> {
        let tiles = self.imp().tiles.borrow();
        let texture = &tiles.frames.first()?.1;
        let stride = texture.width() as usize * 4;
        let mut bytes = vec![0; stride * texture.height() as usize];
        texture.download(&mut bytes, stride);
        let [b, g, r, a] = bytes[..4].try_into().ok()?;
        Some([r, g, b, a])
    }
    #[cfg(test)]
    pub fn ready(&self) -> bool {
        !self.imp().tiles.borrow().frames.is_empty() && self.width() > 8 && self.height() > 8
    }

    #[cfg(test)]
    pub fn covers(&self, view: Area) -> bool {
        let tiles = self.imp().tiles.borrow();
        (view.y..view.y + view.height).all(|y| tiles.frames.iter().any(|(a, _)| {
            let end = if a.y == 0 && tiles.anchor != 0 { tiles.anchor } else { a.y + a.height };
            (a.y..end).contains(&y)
        }))
    }
}
