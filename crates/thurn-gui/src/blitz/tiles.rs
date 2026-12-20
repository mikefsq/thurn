//! Keep the visible page and its neighbors in GTK. The layout viewport in
//! Blitz stays the same size, even when painting beyond the visible area.
//! Opaque RGB frames save a quarter of the pixel storage without reducing
//! lookahead or increasing the number of paints during scrolling.
use super::protocol::Area;
use gtk::{gdk, glib, graphene::Rect, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

struct Tiles<T> {
    extent: (u32, u32),
    // A selection can repaint at any scroll offset. Keep that frame intact
    // and align its neighbors to it, clipping the partial first tile at zero.
    anchor: u32,
    fixed: bool,
    frames: Vec<(Area, T)>,
}

impl<T> Default for Tiles<T> {
    fn default() -> Self {
        Self { extent: (0, 0), anchor: 0, fixed: false, frames: vec![] }
    }
}

impl<T> Tiles<T> {
    fn next(&self, view: Area) -> Option<Area> {
        let &(base, _) = self.frames.first()?;
        if self.fixed {
            return (base != view).then_some(view);
        }
        if (Area { y: view.y, ..base }) != view {
            return Some(view);
        }
        self.wanted(view).find(|a| !self.frames.iter().any(|(key, _)| key == a))
    }

    fn wanted(&self, view: Area) -> impl Iterator<Item = Area> {
        let h = view.height;
        let first = i64::from(self.anchor)
            + (i64::from(view.y) - i64::from(self.anchor)).div_euclid(i64::from(h)) * i64::from(h);
        // Always cover both visible tiles. Prefer the next page in the
        // direction of travel when the display scale limits the cache.
        let down = i64::from(view.y) - first >= i64::from(h / 2);
        let offsets = if down { [0, 1, 2, -1, 3, -2] } else { [0, 1, -1, 2, -2, 3] };
        let pixels = u64::from(view.width) * u64::from(h) * u64::from(view.scale).pow(2);
        let capacity = (8_000_000 / pixels.max(1)).clamp(3, 6) as usize;
        let height = self.extent.1;

        offsets
            .into_iter()
            .filter_map(move |i| {
                let y = first + i * i64::from(h);
                // Only one tile can straddle the start of the document.
                if y <= -i64::from(h) || y >= i64::from(height) {
                    return None;
                }
                Some(Area { y: y.max(0) as u32, ..view })
            })
            .take(capacity)
    }

    fn put(&mut self, area: Area, frame: T, extent: (u32, u32), reset: bool, view: Area) {
        self.extent = extent;
        if reset || self.frames.first().is_none_or(|(base, _)| (Area { y: area.y, ..*base }) != area) {
            self.frames.clear();
            self.anchor = area.y % area.height;
        } else {
            // The scrollbar may have moved while this tile was in flight.
            let wanted: Vec<_> = self.wanted(view).collect();
            if !wanted.contains(&area) {
                return;
            }
            self.frames.retain(|(key, _)| *key != area && wanted.contains(key));
        }
        self.frames.push((area, frame));
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: Area = Area { width: 1200, height: 720, scale: 1, x: 0, y: 0, zoom: 1. };
    const EXTENT: (u32, u32) = (1200, 14400);

    #[test]
    fn smooth_scroll_reuses_frames_in_both_directions() {
        let mut tiles = Tiles::default();
        tiles.put(VIEW, (), EXTENT, true, VIEW);
        let mut paints = 1;
        for step in (0..=90).chain((0..90).rev()) {
            let view = Area { y: step * 24, ..VIEW };
            // After the initial fill, even the newly exposed edge must
            // already be painted before the worker responds.
            for edge in [view.y, view.y + view.height - 1] {
                assert!(tiles.frames.iter().any(|(a, _)| (a.y..a.y + a.height).contains(&edge)));
            }
            while let Some(a) = tiles.next(view) {
                tiles.put(a, (), EXTENT, false, view);
                paints += 1;
                assert!(paints <= 8);
                assert!(tiles.frames.len() <= 6);
            }
        }
        assert_eq!(paints, 8);
    }

    #[test]
    fn hidpi_scroll_edges_stay_prefetched() {
        for scale in [1, 2, 3, 4] {
            let mut tiles = Tiles::default();
            let initial = Area { scale, ..VIEW };
            tiles.put(initial, (), EXTENT, true, initial);
            for step in (0..=90).chain((0..90).rev()) {
                let view = Area { y: step * 24, ..initial };
                for edge in [view.y, view.y + view.height - 1] {
                    assert!(
                        tiles.frames.iter().any(|(a, _)| (a.y..a.y + a.height).contains(&edge)),
                        "unpainted edge at scale {scale}, y={}, edge={edge}", view.y
                    );
                }
                while let Some(a) = tiles.next(view) {
                    tiles.put(a, (), EXTENT, false, view);
                }
                assert!(tiles.frames.len() <= 6);
            }
        }
    }

    #[test]
    fn new_layout_and_selection_discard_old_tiles() {
        let mut tiles = Tiles::default();
        tiles.put(VIEW, 0, EXTENT, true, VIEW);
        let pending = tiles.next(VIEW).unwrap();
        let jump = Area { y: 10405, ..VIEW };
        tiles.put(pending, 1, EXTENT, false, jump);
        assert_eq!(tiles.frames.len(), 1);
        assert_eq!(tiles.next(jump).unwrap().y, 10080);
        tiles.put(jump, 2, EXTENT, true, jump);
        assert_eq!(tiles.frames, [(jump, 2)]);
        assert_eq!(tiles.next(VIEW), Some(VIEW));
        tiles.put(VIEW, 3, EXTENT, false, VIEW);
        assert_eq!(tiles.next(VIEW).unwrap().y, 325);
        for changed in [
            Area { zoom: 1.5, ..VIEW },
            Area { scale: 2, ..VIEW },
            Area { width: 980, ..VIEW },
            Area { x: 30, ..VIEW },
        ] {
            assert_eq!(tiles.next(changed), Some(changed));
            tiles.put(changed, 4, EXTENT, false, changed);
            assert_eq!(tiles.frames, [(changed, 4)]);
        }
    }
}
