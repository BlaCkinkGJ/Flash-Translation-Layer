//! Clean read-through page cache for the page FTL.
//!
//! [`PageCache`] keeps clean copies of mapped logical pages in memory, keyed
//! by LPN and tagged with the paddr the copy came from. A read hit avoids the
//! device read and its request setup. The cache holds no dirty data, so a
//! cached page is always identical to the programmed page `trans_map` maps.
//!
//! The cache is owned by [`crate::ftl::page::PageFtl`] and reached through
//! interior mutability while the flash handle holds its state mutex. The write
//! path refreshes an existing entry through [`PageCache::update`] once the new
//! page is durable.
//!
//! Replacement is a clock hand over the bounded page-buffer array. A hit sets
//! the entry's reference bit, and eviction clears reference bits as the hand
//! passes until it finds an unreferenced buffer. [`PageCache::begin_fill`]
//! hands out the buffer a read miss fills, reusing an existing, evicted, or
//! freed buffer instead of allocating.

use std::collections::HashMap;

/// An in-memory clock-replacement cache of clean page copies.
#[derive(Debug, Default)]
pub struct PageCache {
    capacity: usize,
    page_size: usize,
    /// Cached page metadata by LPN.
    entries: HashMap<usize, CacheEntry>,
    /// Bounded page buffers owned by the cache.
    buffers: Vec<CacheBuffer>,
    /// Buffer indices not currently assigned to an entry.
    free_buffers: Vec<usize>,
    /// Clock hand into `buffers`.
    hand: usize,
}

/// A page buffer reserved for a read miss on one LPN.
///
/// The entry stays invisible until [`Fill::commit`]. Dropping the guard
/// releases the buffer without exposing partial data.
pub struct Fill<'a> {
    cache: &'a mut PageCache,
    lpn: usize,
    paddr: u32,
    buffer_index: usize,
    committed: bool,
}

impl Fill<'_> {
    /// The page buffer to read into.
    pub fn buffer(&mut self) -> &mut [u8] {
        &mut self.cache.buffers[self.buffer_index].bytes
    }

    /// Make the filled buffer visible as the cached copy of `lpn`.
    pub fn commit(mut self) {
        self.committed = true;
        let buffer_index = self.buffer_index;
        self.cache.buffers[buffer_index].lpn = Some(self.lpn);
        self.cache.entries.insert(
            self.lpn,
            CacheEntry {
                paddr: self.paddr,
                buffer_index,
                referenced: false,
            },
        );
    }
}

impl Drop for Fill<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.cache.free_buffers.push(self.buffer_index);
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    paddr: u32,
    buffer_index: usize,
    referenced: bool,
}

#[derive(Debug)]
struct CacheBuffer {
    lpn: Option<usize>,
    bytes: Vec<u8>,
}

impl PageCache {
    /// A cache holding at most `capacity` pages of `page_size` bytes. Zero for
    /// either value leaves caching disabled and allocates nothing.
    #[must_use]
    pub fn new(capacity: usize, page_size: usize) -> Self {
        if capacity == 0 || page_size == 0 {
            Self::default()
        } else {
            PageCache {
                capacity,
                page_size,
                ..Self::default()
            }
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
        self.entries.len()
    }

    /// Whether the cache holds no pages.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Address of the buffer caching `lpn`, for tests that check buffer reuse.
    #[cfg(test)]
    #[must_use]
    pub fn buffer_ptr(&self, lpn: usize) -> Option<*const u8> {
        self.entries
            .get(&lpn)
            .map(|entry| self.buffers[entry.buffer_index].bytes.as_ptr())
    }

    /// Drop every cached page and release the buffers, leaving the cache
    /// disabled. Called by `page::core::close`.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop the cached copy of `lpn`, if any.
    pub fn invalidate(&mut self, lpn: usize) {
        if let Some(entry) = self.entries.remove(&lpn) {
            self.buffers[entry.buffer_index].lpn = None;
            self.free_buffers.push(entry.buffer_index);
        }
    }

    /// Return the cached page for `lpn` when it mirrors `paddr`, marking the
    /// entry referenced. A cache entry tagged with another paddr is stale and
    /// is dropped.
    #[must_use]
    pub fn get(&mut self, lpn: usize, paddr: u32) -> Option<&[u8]> {
        let (buffer_index, stale) = match self.entries.get_mut(&lpn) {
            None => return None,
            Some(entry) if entry.paddr == paddr => {
                entry.referenced = true;
                (entry.buffer_index, false)
            }
            Some(entry) => (entry.buffer_index, true),
        };
        if stale {
            self.invalidate(lpn);
            return None;
        }
        Some(self.buffers[buffer_index].bytes.as_slice())
    }

    /// Refresh the cached copy of `lpn` with the newly written `page` and
    /// retag it with `paddr`. An LPN that is not cached stays absent.
    pub fn update(&mut self, lpn: usize, paddr: u32, page: &[u8]) {
        if page.len() != self.page_size {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&lpn) {
            self.buffers[entry.buffer_index].bytes.copy_from_slice(page);
            entry.paddr = paddr;
            entry.referenced = true;
        }
    }

    /// Reserve a page buffer for reading `lpn` tagged with `paddr`.
    ///
    /// Reuses the existing buffer for `lpn`, a freed buffer, an evicted
    /// buffer, or allocates one while the cache is still warming. Returns
    /// `None` when the cache is disabled.
    #[must_use]
    pub fn begin_fill(&mut self, lpn: usize, paddr: u32) -> Option<Fill<'_>> {
        if self.capacity == 0 || self.page_size == 0 {
            return None;
        }
        if let Some(entry) = self.entries.remove(&lpn) {
            self.buffers[entry.buffer_index].lpn = None;
            self.free_buffers.push(entry.buffer_index);
        }

        let buffer_index = if let Some(index) = self.free_buffers.pop() {
            index
        } else if self.buffers.len() < self.capacity {
            self.buffers.push(CacheBuffer {
                lpn: None,
                bytes: vec![0u8; self.page_size],
            });
            self.buffers.len() - 1
        } else {
            self.evict_clock()
        };
        Some(Fill {
            cache: self,
            lpn,
            paddr,
            buffer_index,
            committed: false,
        })
    }

    /// Cache a clean copy of `page` for `lpn`, tagged with `paddr`.
    ///
    /// A page of the wrong length is ignored, since every page in one FTL has
    /// the same size. An existing entry for `lpn` is replaced in place. A full
    /// cache evicts a victim through the clock hand first.
    pub fn insert(&mut self, lpn: usize, paddr: u32, page: &[u8]) {
        if page.len() != self.page_size {
            return;
        }
        if let Some(mut fill) = self.begin_fill(lpn, paddr) {
            fill.buffer().copy_from_slice(page);
            fill.commit();
        }
    }

    /// Pick a victim page buffer with the clock hand, clearing reference bits
    /// as the hand advances. The caller reuses the returned buffer.
    fn evict_clock(&mut self) -> usize {
        let len = self.buffers.len();
        (0..2 * len)
            .find_map(|_| {
                let index = self.hand;
                self.hand = (index + 1) % len;
                let lpn = self.buffers[index].lpn?;
                let referenced = self.entries.get_mut(&lpn).is_some_and(|entry| {
                    let referenced = entry.referenced;
                    entry.referenced = false;
                    referenced
                });
                if referenced {
                    return None;
                }
                self.entries.remove(&lpn);
                self.buffers[index].lpn = None;
                Some(index)
            })
            .expect("the clock hand clears every reference bit in one pass")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(capacity: usize) -> PageCache {
        PageCache::new(capacity, 8)
    }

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
    fn zero_page_size_disables_the_cache() {
        let mut cache = PageCache::new(2, 0);
        cache.insert(0, 1, &[]);
        assert_eq!(cache.capacity(), 0);
        assert!(cache.is_empty());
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
    fn full_cache_evicts_one_victim() {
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
    fn clock_clears_reference_bits_before_evicting() {
        let mut cache = cache(2);
        cache.insert(0, 10, &page(0, 8));
        cache.insert(1, 11, &page(1, 8));
        assert!(cache.get(0, 10).is_some());
        assert!(cache.get(1, 11).is_some());

        cache.insert(2, 12, &page(2, 8));

        assert_eq!(cache.len(), 2);
        assert!(cache.get(0, 10).is_none());
        assert!(cache.get(1, 11).is_some());
        assert!(cache.get(2, 12).is_some());
    }

    #[test]
    fn clock_hand_advances_across_evictions() {
        let mut cache = cache(2);
        cache.insert(0, 10, &page(0, 8));
        cache.insert(1, 11, &page(1, 8));

        cache.insert(2, 12, &page(2, 8));
        assert!(cache.get(0, 10).is_none());

        cache.insert(3, 13, &page(3, 8));
        assert!(cache.get(1, 11).is_none());
        assert!(cache.get(2, 12).is_some());
        assert!(cache.get(3, 13).is_some());
    }

    #[test]
    fn fill_commits_into_the_reserved_buffer() {
        let mut cache = cache(1);
        let ptr = {
            let mut fill = cache.begin_fill(0, 10).expect("cache enabled");
            let ptr = fill.buffer().as_ptr();
            fill.buffer().copy_from_slice(&page(3, 8));
            fill.commit();
            ptr
        };
        assert_eq!(cache.buffer_ptr(0), Some(ptr));
        assert_eq!(cache.get(0, 10), Some(page(3, 8).as_slice()));
    }

    #[test]
    fn aborted_fill_is_not_visible_and_reuses_the_buffer() {
        let mut cache = cache(1);
        let first_ptr = {
            let mut fill = cache.begin_fill(0, 10).expect("cache enabled");
            let ptr = fill.buffer().as_ptr();
            fill.buffer()[0] = 0x99;
            ptr
        };
        assert!(cache.is_empty());
        assert_eq!(cache.get(0, 10), None);

        let mut fill = cache.begin_fill(1, 11).expect("buffer released");
        assert_eq!(fill.buffer().as_ptr(), first_ptr);
        fill.buffer().copy_from_slice(&page(4, 8));
        fill.commit();
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(1, 11), Some(page(4, 8).as_slice()));
    }

    #[test]
    fn update_refreshes_only_existing_entries() {
        let mut cache = cache(2);
        cache.update(5, 50, &page(9, 8));
        assert!(cache.is_empty());

        cache.insert(5, 50, &page(1, 8));
        cache.update(5, 51, &page(2, 8));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(5, 51), Some(page(2, 8).as_slice()));
    }

    #[test]
    fn update_marks_the_entry_referenced() {
        let mut cache = cache(2);
        cache.insert(0, 10, &page(1, 8));
        cache.insert(1, 11, &page(2, 8));

        cache.update(0, 12, &page(3, 8));
        cache.insert(2, 13, &page(4, 8));

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(0, 12), Some(page(3, 8).as_slice()));
        assert!(cache.get(1, 11).is_none());
        assert_eq!(cache.get(2, 13), Some(page(4, 8).as_slice()));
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
