//! Damage-tracked CPU tiles for the Tier-0 host.
//!
//! The host keeps a grid of screen tiles and re-rasterizes only the tiles
//! touched since the last frame. Burst updates between frames coalesce into
//! one tile set, and a frame with no damage draws nothing, so an idle
//! document keeps the frame loop asleep.

use std::collections::BTreeSet;

/// The side length of one CPU tile in pixels.
pub const TILE_SIZE: u32 = 256;

/// The grid position of a tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileIndex {
    pub col: u32,
    pub row: u32,
}

/// A pixel rectangle in the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// The dirty tile grid for one viewport.
pub struct DamageTiles {
    width: u32,
    height: u32,
    dirty: BTreeSet<TileIndex>,
}

impl DamageTiles {
    /// A new viewport starts fully dirty so the first frame paints everything.
    pub fn new(width: u32, height: u32) -> Self {
        let mut tiles = Self {
            width,
            height,
            dirty: BTreeSet::new(),
        };
        tiles.mark_all_dirty();
        tiles
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Resize invalidates every visible tile, because the layout reflows.
    pub fn resize(&mut self, width: u32, height: u32) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.dirty.clear();
        self.mark_all_dirty();
    }

    /// Marks every tile that overlaps `rect`. Returns false when `rect` lies
    /// outside the viewport or has no area.
    pub fn mark_dirty(&mut self, rect: Rect) -> bool {
        let Some((first_col, first_row, last_col, last_row)) = self.tile_range(rect) else {
            return false;
        };
        for row in first_row..=last_row {
            for col in first_col..=last_col {
                self.dirty.insert(TileIndex { col, row });
            }
        }
        true
    }

    pub fn mark_all_dirty(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let last_col = (self.width - 1) / TILE_SIZE;
        let last_row = (self.height - 1) / TILE_SIZE;
        for row in 0..=last_row {
            for col in 0..=last_col {
                self.dirty.insert(TileIndex { col, row });
            }
        }
    }

    pub fn has_damage(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty.len()
    }

    /// Consumes all damage as the tiles to re-rasterize for the next frame.
    /// An empty result means the frame is a no-op and nothing is submitted.
    pub fn take_damage(&mut self) -> Vec<TileIndex> {
        std::mem::take(&mut self.dirty).into_iter().collect()
    }

    /// The viewport-clipped rectangle of a tile, if the tile is visible.
    pub fn tile_rect(&self, index: TileIndex) -> Option<Rect> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let last_col = (self.width - 1) / TILE_SIZE;
        let last_row = (self.height - 1) / TILE_SIZE;
        if index.col > last_col || index.row > last_row {
            return None;
        }
        let x = index.col * TILE_SIZE;
        let y = index.row * TILE_SIZE;
        Some(Rect {
            x: x as i32,
            y: y as i32,
            width: TILE_SIZE.min(self.width - x),
            height: TILE_SIZE.min(self.height - y),
        })
    }

    fn tile_range(&self, rect: Rect) -> Option<(u32, u32, u32, u32)> {
        let left = i64::from(rect.x).max(0);
        let top = i64::from(rect.y).max(0);
        let right = (i64::from(rect.x) + i64::from(rect.width)).min(i64::from(self.width));
        let bottom = (i64::from(rect.y) + i64::from(rect.height)).min(i64::from(self.height));
        if right <= left || bottom <= top {
            return None;
        }
        let tile = i64::from(TILE_SIZE);
        let first_col = left / tile;
        let last_col = (right - 1) / tile;
        let first_row = top / tile;
        let last_row = (bottom - 1) / tile;
        Some((
            first_col as u32,
            first_row as u32,
            last_col as u32,
            last_row as u32,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_grid_starts_dirty_then_idles() {
        let mut tiles = DamageTiles::new(512, 300);
        assert_eq!(tiles.dirty_count(), 4);
        let damage = tiles.take_damage();
        assert_eq!(damage.len(), 4);
        assert!(!tiles.has_damage());
        assert!(tiles.take_damage().is_empty());
    }

    #[test]
    fn burst_marks_coalesce_into_one_frame() {
        let mut tiles = DamageTiles::new(1024, 1024);
        tiles.take_damage();
        assert!(tiles.mark_dirty(Rect::new(10, 20, 30, 40)));
        assert!(tiles.mark_dirty(Rect::new(100, 100, 50, 50)));
        assert_eq!(tiles.dirty_count(), 1);
        assert_eq!(tiles.take_damage(), vec![TileIndex { col: 0, row: 0 }]);
    }

    #[test]
    fn damage_clips_to_the_viewport() {
        let mut tiles = DamageTiles::new(300, 300);
        tiles.take_damage();
        assert!(!tiles.mark_dirty(Rect::new(-50, -50, 40, 40)));
        assert!(!tiles.mark_dirty(Rect::new(400, 0, 10, 10)));
        assert!(!tiles.mark_dirty(Rect::new(0, 0, 0, 10)));
        assert!(tiles.mark_dirty(Rect::new(260, 260, 400, 400)));
        assert_eq!(
            tiles.take_damage(),
            vec![TileIndex { col: 1, row: 1 }]
        );
    }

    #[test]
    fn resize_invalidates_the_new_viewport() {
        let mut tiles = DamageTiles::new(512, 512);
        tiles.take_damage();
        tiles.resize(512, 512);
        assert!(!tiles.has_damage());
        tiles.resize(300, 300);
        assert_eq!(tiles.dirty_count(), 4);
        assert_eq!(tiles.width(), 300);
        assert_eq!(tiles.height(), 300);
    }

    #[test]
    fn edge_tiles_clip_to_the_viewport() {
        let tiles = DamageTiles::new(300, 300);
        assert_eq!(
            tiles.tile_rect(TileIndex { col: 1, row: 1 }),
            Some(Rect::new(256, 256, 44, 44))
        );
        assert_eq!(tiles.tile_rect(TileIndex { col: 2, row: 0 }), None);
    }

    #[test]
    fn zero_sized_viewport_has_no_tiles() {
        let mut tiles = DamageTiles::new(0, 0);
        assert!(!tiles.has_damage());
        assert_eq!(tiles.dirty_count(), 0);
        assert!(!tiles.mark_dirty(Rect::new(0, 0, 10, 10)));
        assert_eq!(tiles.tile_rect(TileIndex { col: 0, row: 0 }), None);
    }
}
