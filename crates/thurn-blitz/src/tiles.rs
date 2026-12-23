//! Which parts of a page stay painted: the visible frame and its neighbours.
//! The layout viewport keeps its size, even when painting beyond the visible area.
use crate::Area;

pub struct Tiles<T> {
    pub extent: (u32, u32),
    // A selection can repaint at any scroll offset. Keep that frame intact
    // and align its neighbors to it, clipping the partial first tile at zero.
    pub anchor: u32,
    pub fixed: bool,
    pub frames: Vec<(Area, T)>,
}

impl<T> Default for Tiles<T> {
    fn default() -> Self {
        Self { extent: (0, 0), anchor: 0, fixed: false, frames: vec![] }
    }
}

impl<T> Tiles<T> {
    pub fn next(&self, view: Area) -> Option<Area> {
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

    pub fn put(&mut self, area: Area, frame: T, extent: (u32, u32), reset: bool, view: Area) {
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
