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
//! Replacement is LRU. `order` holds the insertion and hit order, and
//! `entries` owns each page buffer. Evicted buffers move to `free_buffers`
//! and are reused by the next insertion, so a full cache stops allocating
//! page buffers.

use std::collections::{BTreeMap, HashMap};

/// An in-memory LRU cache of clean page copies.
#[derive(Debug, Default)]
pub struct PageCache {
    capacity: usize,
    page_size: usize,
    /// Cached pages by LPN. Each entry owns its page buffer.
    entries: HashMap<usize, CacheEntry>,
    /// LPNs in access order, oldest first, keyed by a monotonic tick.
    order: BTreeMap<u64, usize>,
    next_tick: u64,
    /// Buffers released by eviction or invalidation, ready for reuse.
    free_buffers: Vec<Vec<u8>>,
}

#[derive(Debug)]
struct CacheEntry {
    paddr: u32,
    tick: u64,
    buffer: Vec<u8>,
}

impl PageCache {
    /// A cache holding at most `capacity` pages of `page_size` bytes. Zero for
    /// either value leaves caching disabled and allocates nothing. Returns
    /// `None` when the total size does not fit an addressable allocation.
    #[must_use]
    pub fn try_new(capacity: usize, page_size: usize) -> Option<Self> {
        if capacity == 0 || page_size == 0 {
            return Some(Self::default());
        }
        if capacity > isize::MAX as usize / page_size {
            return None;
        }
        Some(PageCache {
            capacity,
            page_size,
            ..Self::default()
        })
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
        self.entries.len()
    }

    /// Whether the cache holds no pages.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every cached page and release the buffers, leaving the cache
    /// disabled. Called by `page_core::close`.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop the cached copy of `lpn`, if any. Called when a write changes its
    /// mapping.
    pub fn invalidate(&mut self, lpn: usize) {
        if let Some(entry) = self.remove(lpn) {
            self.free_buffers.push(entry.buffer);
        }
    }

    /// Return the cached page for `lpn` when it mirrors `paddr`, promoting it
    /// to most recently used. A cache entry tagged with another paddr is stale
    /// and is dropped.
    pub fn get(&mut self, lpn: usize, paddr: u32) -> Option<&[u8]> {
        let stale = self.entries.get(&lpn)?.paddr != paddr;
        if stale {
            self.invalidate(lpn);
            return None;
        }

        let tick = self.tick();
        let entry = self.entries.get_mut(&lpn)?;
        let old = entry.tick;
        entry.tick = tick;
        self.order.remove(&old);
        self.order.insert(tick, lpn);
        Some(entry.buffer.as_slice())
    }

    /// Cache a clean copy of `page` for `lpn`, tagged with `paddr`.
    ///
    /// A page of the wrong length is ignored, since every page in one FTL has
    /// the same size. An existing entry for `lpn` is replaced in place. A full
    /// cache evicts the least recently used entry first, and the evicted buffer
    /// is reused.
    pub fn insert(&mut self, lpn: usize, paddr: u32, page: &[u8]) {
        if self.capacity == 0 || page.len() != self.page_size {
            return;
        }

        let tick = self.tick();
        if let Some(entry) = self.entries.get_mut(&lpn) {
            entry.buffer.copy_from_slice(page);
            entry.paddr = paddr;
            let old = entry.tick;
            entry.tick = tick;
            self.order.remove(&old);
            self.order.insert(tick, lpn);
            return;
        }

        while self.entries.len() >= self.capacity {
            let Some((_, victim)) = self.order.pop_first() else {
                break;
            };
            if let Some(entry) = self.remove(victim) {
                self.free_buffers.push(entry.buffer);
            }
        }

        let mut buffer = self.free_buffers.pop().unwrap_or_default();
        buffer.clear();
        if buffer.try_reserve_exact(self.page_size).is_err() {
            return;
        }
        buffer.extend_from_slice(page);
        self.entries.insert(
            lpn,
            CacheEntry {
                paddr,
                tick,
                buffer,
            },
        );
        self.order.insert(tick, lpn);
    }

    fn tick(&mut self) -> u64 {
        let tick = self.next_tick;
        self.next_tick = self.next_tick.wrapping_add(1);
        tick
    }

    fn remove(&mut self, lpn: usize) -> Option<CacheEntry> {
        let entry = self.entries.remove(&lpn)?;
        self.order.remove(&entry.tick);
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(capacity: usize) -> PageCache {
        PageCache::try_new(capacity, 8).expect("small cache")
    }

    fn page(fill: u8, page_size: usize) -> Vec<u8> {
        vec![fill; page_size]
    }

    #[test]
    fn zero_capacity_disables_the_cache() {
        let mut cache = PageCache::try_new(0, 8).expect("disabled cache");
        cache.insert(0, 1, &page(7, 8));
        assert_eq!(cache.capacity(), 0);
        assert!(cache.is_empty());
        assert_eq!(cache.get(0, 1), None);
    }

    #[test]
    fn impossible_capacity_is_rejected() {
        assert!(PageCache::try_new(usize::MAX, 8).is_none());
    }

    #[test]
    fn insert_and_get_mirror_the_paddr() {
        let mut cache = cache(2);
        let first = page(0x11, 8);
        cache.insert(3, 100, &first);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(3, 100), Some(first.as_slice()));
        assert_eq!(cache.get(3, 101), None);
        assert!(cache.is_empty());
    }

    #[test]
    fn insert_of_wrong_page_size_is_ignored() {
        let mut cache = cache(2);
        cache.insert(0, 1, &[0u8; 7]);
        assert!(cache.is_empty());
    }

    #[test]
    fn replacing_an_lpn_updates_data_and_paddr_in_place() {
        let mut cache = cache(2);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(0, 11, &page(2, 8));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(0, 11), Some(page(2, 8).as_slice()));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn full_cache_evicts_one_lru_victim() {
        let mut cache = cache(2);
        cache.insert(0, 10, &page(0, 8));
        cache.insert(1, 11, &page(1, 8));
        assert!(cache.get(0, 10).is_some());
        cache.insert(2, 12, &page(2, 8));

        assert_eq!(cache.len(), 2);
        assert!(cache.get(1, 11).is_none());
        assert!(cache.get(0, 10).is_some());
        assert!(cache.get(2, 12).is_some());
    }

    #[test]
    fn evicted_buffer_is_reused() {
        let mut cache = cache(1);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(1, 11, &page(2, 8));

        assert_eq!(cache.len(), 1);
        assert!(cache.free_buffers.is_empty());
        assert_eq!(cache.get(1, 11), Some(page(2, 8).as_slice()));
    }

    #[test]
    fn invalidate_and_clear_drop_copies() {
        let mut cache = cache(2);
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
