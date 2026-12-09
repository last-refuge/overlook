use super::{request_range, OVERSCAN};
use crate::browser_engine::{TileKey, MAX_DOCUMENT_HEIGHT, TILE_LIMIT};

pub(super) struct CachedTile<T> {
    pub(super) left: u32,
    pub(super) top: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) used: u64,
    pub(super) image: T,
}

impl<T> CachedTile<T> {
    pub(super) fn key(&self) -> TileKey {
        TileKey { left: self.left, top: self.top }
    }
}

/// Both encoded and decoded storage are bounded. Invalidation leaves the active
/// decode running, but its generation can never publish into the new document.
pub(super) struct Tiles<T> {
    pub(super) generation: u64,
    pub(super) revision: Option<u64>,
    pub(super) awaiting_revision: bool,
    pub(super) in_flight: bool,
    pub(super) pending: Vec<EncodedTile>,
    pub(super) cached: Vec<CachedTile<T>>,
    pub(super) visible: (u32, u32),
    pub(super) columns: (u32, u32),
    pub(super) clock: u64,
}

impl<T> Tiles<T> {
    pub(super) fn new() -> Self {
        Self {
            generation: 0,
            revision: None,
            awaiting_revision: false,
            in_flight: false,
            pending: Vec::new(),
            cached: Vec::new(),
            visible: (0, 0),
            columns: (0, u32::MAX),
            clock: 0,
        }
    }

    pub(super) fn freeze(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
    }

    pub(super) fn invalidate(&mut self) {
        self.freeze();
        self.cached.clear();
    }

    pub(super) fn reset(&mut self) {
        self.invalidate();
        self.revision = None;
        self.awaiting_revision = false;
    }

    pub(super) fn revision(&mut self, revision: u64) -> bool {
        if self.revision.is_some_and(|old| revision < old)
            || (self.awaiting_revision && self.revision == Some(revision))
        {
            return false;
        }
        if self.revision != Some(revision) || self.awaiting_revision {
            // Reflow changes the live DOM, not the message identity. Keep the
            // previous paint until replacement tiles arrive; never flash blank.
            self.freeze();
            self.revision = Some(revision);
            self.awaiting_revision = false;
        }
        true
    }

    pub(super) fn visible(&mut self, range: (u32, u32)) {
        self.visible = range;
        // Refresh cached overscan too: the worker skips already-captured offsets
        // on range requests, so evicting those ahead of older offscreen tiles
        // could leave a hole when the native viewport reaches them.
        let requested = request_range(range, MAX_DOCUMENT_HEIGHT);
        let warm = if requested.0 == requested.1 {
            (0, 0)
        } else {
            (
                requested.0.saturating_sub(OVERSCAN) / OVERSCAN * OVERSCAN,
                requested
                    .1
                    .saturating_add(OVERSCAN)
                    .min(MAX_DOCUMENT_HEIGHT),
            )
        };
        let columns = self.columns;
        self.cached.sort_by_key(|tile| {
            (!(overlaps(tile.top, tile.height, requested) && overlaps(tile.left, tile.width, columns)), tile.top, tile.left)
        });
        for tile in &mut self.cached {
            if overlaps(tile.top, tile.height, warm) && overlaps(tile.left, tile.width, columns) {
                self.clock += 1;
                tile.used = self.clock;
            }
        }
    }

    pub(super) fn columns(&mut self, range: (u32, u32)) {
        self.columns = range;
    }

    pub(super) fn shows(&self, left: u32, width: u32, top: u32, height: u32) -> bool {
        overlaps(top, height, self.visible) && overlaps(left, width, self.columns)
    }

    pub(super) fn offer(&mut self, tile: EncodedTile) -> Option<TileKey> {
        if self.awaiting_revision || !self.revision(tile.revision) {
            return None;
        }
        // Coalesce by offset within the current revision, not across offsets.
        self.pending.retain(|old| old.key() != tile.key());
        self.pending.push(tile);
        if self.pending.len() > TILE_LIMIT {
            let victim = self
                .pending
                .iter()
                .position(|tile| !self.shows(tile.left, tile.width, tile.top, tile.height))
                .unwrap_or(0);
            return Some(self.pending.remove(victim).key());
        }
        None
    }

    pub(super) fn start(&mut self) -> Option<(u64, EncodedTile)> {
        if self.in_flight || self.pending.is_empty() {
            return None;
        }
        let next = self
            .pending
            .iter()
            .position(|tile| self.shows(tile.left, tile.width, tile.top, tile.height))
            .unwrap_or(0);
        self.in_flight = true;
        Some((self.generation, self.pending.remove(next)))
    }

    pub(super) fn finish(&mut self, generation: u64, key: TileKey, revision: u64) -> bool {
        self.in_flight = false;
        generation == self.generation
            && self.revision == Some(revision)
            && !self.awaiting_revision
            && !self.pending.iter().any(|tile| tile.key() == key)
    }

    pub(super) fn insert(&mut self, key: TileKey, width: u32, height: u32, image: T) -> Option<TileKey> {
        self.cached.retain(|tile| tile.key() != key);
        self.clock += 1;
        self.cached.push(CachedTile {
            left: key.left,
            top: key.top,
            width,
            height,
            used: self.clock,
            image,
        });
        if self.cached.len() > TILE_LIMIT {
            // Visible tiles are pinned before all overscan/offscreen entries.
            let victim = self
                .cached
                .iter()
                .enumerate()
                .min_by_key(|(_, tile)| (self.shows(tile.left, tile.width, tile.top, tile.height), tile.used))
                .map(|(index, _)| index)
                .unwrap();
            return Some(self.cached.remove(victim).key());
        }
        None
    }
}

pub(super) fn overlaps(top: u32, height: u32, visible: (u32, u32)) -> bool {
    top < visible.1 && top.saturating_add(height) > visible.0
}

pub(super) struct EncodedTile {
    pub(super) bytes: Vec<u8>,
    pub(super) view_width: u32,
    pub(super) left: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) top: u32,
    pub(super) revision: u64,
}

impl EncodedTile {
    pub(super) fn key(&self) -> TileKey {
        TileKey { left: self.left, top: self.top }
    }
}
