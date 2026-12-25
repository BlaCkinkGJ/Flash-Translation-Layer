//! Clean read-through page cache for the page FTL.
//!
//! [`PageCache`] keeps clean copies of mapped logical pages in memory, keyed
//! by LPN and tagged with the paddr the copy came from. A read hit avoids the
//! device read and its request setup. The cache holds no dirty data, so a
//! cached page is always identical to the programmed page `trans_map` maps.
//!
//! The cache is owned by [`crate::ftl::PageFtl`] and every access happens under
//! [`crate::ftl::PageFtlLock`], so it has no lock of its own. A write that
//! changes `trans_map` invalidates the LPN through [`PageCache::invalidate`].
//!
//! Replacement is LRU with one victim per insertion. Slots and page buffers
//! are reused, so a miss after the cache warms up does not allocate.

use std::collections::HashMap;

/// An in-memory LRU cache of clean page copies.
#[derive(Debug, Default)]
pub struct PageCache {
    capacity: usize,
    page_size: usize,
    entries: Vec<Option<CacheEntry>>,
    free_slots: Vec<usize>,
    index: HashMap<usize, usize>,
    mru: Option<usize>,
    lru: Option<usize>,
    free_buffers: Vec<Vec<u8>>,
}

#[derive(Debug)]
struct CacheEntry {
    lpn: usize,
    paddr: u32,
    buffer: Vec<u8>,
    /// Slot nearer the MRU end, or `None` when this slot is the MRU.
    newer: Option<usize>,
    /// Slot nearer the LRU end, or `None` when this slot is the LRU.
    older: Option<usize>,
}

impl PageCache {
    /// A cache holding at most `capacity` pages of `page_size` bytes. Zero for
    /// either value leaves caching disabled and allocates nothing.
    #[must_use]
    pub fn new(capacity: usize, page_size: usize) -> Self {
        if capacity == 0 || page_size == 0 {
            return Self::default();
        }
        PageCache {
            capacity,
            page_size,
            entries: Vec::with_capacity(capacity),
            free_slots: Vec::new(),
            index: HashMap::new(),
            mru: None,
            lru: None,
            free_buffers: Vec::new(),
        }
    }

    /// Maximum number of cached pages.
    #[cfg(test)]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of pages currently cached.
    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Whether the cache holds no pages.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Drop every cached page and release the buffers, leaving the cache
    /// disabled. Called by `page_core::close`.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop the cached copy of `lpn`, if any. Called when a write changes its
    /// mapping.
    pub fn invalidate(&mut self, lpn: usize) {
        if let Some(&slot) = self.index.get(&lpn) {
            self.remove_slot(slot);
        }
    }

    /// Return the cached page for `lpn` when it mirrors `paddr`, promoting it
    /// to most recently used. A cache entry tagged with another paddr is stale
    /// and is dropped.
    pub fn get(&mut self, lpn: usize, paddr: u32) -> Option<&[u8]> {
        let slot = *self.index.get(&lpn)?;
        let matches = self
            .entries
            .get(slot)
            .and_then(Option::as_ref)
            .is_some_and(|entry| entry.paddr == paddr);
        if !matches {
            self.remove_slot(slot);
            return None;
        }
        self.promote(slot);
        self.entries
            .get(slot)
            .and_then(Option::as_ref)
            .map(|entry| entry.buffer.as_slice())
    }

    /// Cache a clean copy of `page` for `lpn`, tagged with `paddr`.
    ///
    /// A page of the wrong length is ignored, since every page in one FTL has
    /// the same size. An existing entry for `lpn` is replaced in place. A full
    /// cache evicts the least recently used entry first, and the evicted slot
    /// and buffer are reused.
    pub fn insert(&mut self, lpn: usize, paddr: u32, page: &[u8]) {
        if self.capacity == 0 || page.len() != self.page_size {
            return;
        }

        if let Some(&slot) = self.index.get(&lpn) {
            let entry = self.entries[slot]
                .as_mut()
                .expect("cache index points at an occupied slot");
            entry.paddr = paddr;
            entry.buffer.copy_from_slice(page);
            self.promote(slot);
            return;
        }

        while self.index.len() >= self.capacity {
            let Some(tail) = self.lru else {
                break;
            };
            self.remove_slot(tail);
        }

        let slot = match self.free_slots.pop() {
            Some(slot) => slot,
            None => {
                let slot = self.entries.len();
                if slot >= self.capacity {
                    return;
                }
                self.entries.push(None);
                slot
            }
        };

        let mut buffer = self
            .free_buffers
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(self.page_size));
        buffer.clear();
        buffer.extend_from_slice(page);

        let head = self.mru;
        self.entries[slot] = Some(CacheEntry {
            lpn,
            paddr,
            buffer,
            newer: None,
            older: head,
        });
        if let Some(head) = head {
            self.entries[head]
                .as_mut()
                .expect("MRU slot is occupied")
                .newer = Some(slot);
        } else {
            self.lru = Some(slot);
        }
        self.mru = Some(slot);
        self.index.insert(lpn, slot);
    }

    /// Unlink `slot` from the recency list, return its buffer to the pool and
    /// make the slot free. Removing an empty slot is a no-op.
    fn remove_slot(&mut self, slot: usize) {
        let Some(entry) = self.entries.get_mut(slot).and_then(Option::take) else {
            return;
        };
        self.index.remove(&entry.lpn);

        match entry.newer {
            Some(newer) => {
                self.entries[newer]
                    .as_mut()
                    .expect("newer slot is occupied")
                    .older = entry.older;
            }
            None => self.mru = entry.older,
        }
        match entry.older {
            Some(older) => {
                self.entries[older]
                    .as_mut()
                    .expect("older slot is occupied")
                    .newer = entry.newer;
            }
            None => self.lru = entry.newer,
        }

        self.free_slots.push(slot);
        self.free_buffers.push(entry.buffer);
    }

    /// Move `slot` to the MRU end of the recency list.
    fn promote(&mut self, slot: usize) {
        if self.mru == Some(slot) {
            return;
        }
        let (newer, older) = {
            let entry = self.entries[slot]
                .as_ref()
                .expect("promoted slot is occupied");
            (entry.newer, entry.older)
        };

        match newer {
            Some(newer) => {
                self.entries[newer]
                    .as_mut()
                    .expect("newer slot is occupied")
                    .older = older;
            }
            None => self.mru = older,
        }
        match older {
            Some(older) => {
                self.entries[older]
                    .as_mut()
                    .expect("older slot is occupied")
                    .newer = newer;
            }
            None => self.lru = newer,
        }

        let head = self.mru;
        {
            let entry = self.entries[slot]
                .as_mut()
                .expect("promoted slot is occupied");
            entry.newer = None;
            entry.older = head;
        }
        if let Some(head) = head {
            self.entries[head]
                .as_mut()
                .expect("MRU slot is occupied")
                .newer = Some(slot);
        } else {
            self.lru = Some(slot);
        }
        self.mru = Some(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(fill: u8, page_size: usize) -> Vec<u8> {
        vec![fill; page_size]
    }

    #[test]
    fn zero_capacity_disables_the_cache() {
        let mut cache = PageCache::new(0, 8);
        cache.insert(0, 1, &page(7, 8));
        assert_eq!(cache.capacity(), 0);
        assert!(cache.is_empty());
        assert_eq!(cache.get(0, 1), None);
    }

    #[test]
    fn insert_and_get_mirror_the_paddr() {
        let mut cache = PageCache::new(2, 8);
        let first = page(0x11, 8);
        cache.insert(3, 100, &first);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(3, 100), Some(first.as_slice()));
        assert_eq!(cache.get(3, 101), None);
        assert!(cache.is_empty());
    }

    #[test]
    fn insert_of_wrong_page_size_is_ignored() {
        let mut cache = PageCache::new(2, 8);
        cache.insert(0, 1, &[0u8; 7]);
        assert!(cache.is_empty());
    }

    #[test]
    fn replacing_an_lpn_updates_data_and_paddr_in_place() {
        let mut cache = PageCache::new(2, 8);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(0, 11, &page(2, 8));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(0, 11), Some(page(2, 8).as_slice()));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn full_cache_evicts_one_lru_victim() {
        let mut cache = PageCache::new(2, 8);
        cache.insert(0, 10, &page(0, 8));
        cache.insert(1, 11, &page(1, 8));
        // Promote 0, so 1 becomes the least recently used entry.
        assert!(cache.get(0, 10).is_some());
        cache.insert(2, 12, &page(2, 8));

        assert_eq!(cache.len(), 2);
        assert!(cache.get(1, 11).is_none());
        assert!(cache.get(0, 10).is_some());
        assert!(cache.get(2, 12).is_some());
    }

    #[test]
    fn evicted_slot_and_buffer_are_reused() {
        let mut cache = PageCache::new(1, 8);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(1, 11, &page(2, 8));

        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.free_slots.len(), 0);
        assert_eq!(cache.free_buffers.len(), 0);
        assert_eq!(cache.get(1, 11), Some(page(2, 8).as_slice()));
    }

    #[test]
    fn invalidate_and_clear_drop_copies() {
        let mut cache = PageCache::new(2, 8);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(1, 11, &page(2, 8));
        cache.invalidate(0);
        assert_eq!(cache.get(0, 10), None);
        assert_eq!(cache.len(), 1);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.capacity(), 0);
    }
}
