//! LRU cache ported from `include/lru.h` + `util/lru.c`.
//!
//! `lru_node` / `lru_cache` are `#[repr(C)]` mirrors, with the `nil` sentinel
//! embedded so `head` points inside the cache allocation, exactly as in C.
//! `cache->capacity` / `cache->size` offsets are the contract, pinned by
//! `layout_matches_c` and the `LRU_STATIC_ASSERT`s in `include/lru.h`.
//! `util/lru.c` is gone (Task 16a). `include/lru.h` keeps the structs, layout
//! assertions and prototypes.
//!
//! Deviations from C:
//! - `ffi_lru_init` / `ffi_lru_put` cannot fail with `NULL` / `-ENOMEM`:
//!   `Box` aborts on OOM, as in `src/list.rs`.
//! - Eviction stops and logs when the list is empty while `size` says
//!   otherwise. C unlinks the sentinel there and `free()`s it, corrupting the
//!   heap. Both reach that state the same way: a failing dealloc callback
//!   returns early and skips the `size` decrement. See
//!   `eviction_on_desynced_size_does_not_free_the_sentinel`.
//! - `ffi_lru_free` frees the cache even when the dealloc callback fails (C
//!   returns early and leaks it). The remaining nodes still leak, matching C.
//! - No `LruCache<K, V>` generic: the C ABI pins a `u64 -> uintptr_t` shape and
//!   no Rust consumer exists yet. Revisit with the `page_write.rs` /
//!   `page_gc.rs` ports (Tasks 10-11).
//! - `get` is O(1) via a `HashMap` index keyed on the newest node, replacing
//!   C's linear scan. Equivalent: eviction takes the tail (oldest) first, so of
//!   two nodes sharing a key the newer one outlives the older.
//! - Read and write the cache only through its `*mut lru_cache`: a whole-cache
//!   reference conflicts with the node pointers inside the allocation, which
//!   Tree Borrows rejects. `make cargo-miri` is the gate.
//! - Eviction is C's, not evict-one: a `put` into a full cache evicts
//!   `capacity` entries, i.e. drains it. Pinned by
//!   `eviction_drains_whole_cache_when_full`.

use crate::{pr_debug, pr_err};
use std::collections::HashMap;
use std::os::raw::c_int;
use std::ptr;

/// Callback for each evicted or freed entry. Mirrors `lru_dealloc_fn` in
/// `include/lru.h` (renamed for Rust's `non_camel_case_types`, same ABI).
/// `0` means success.
pub type LruDeallocFn = Option<unsafe extern "C" fn(u64, usize) -> c_int>;

/// Mirrors `struct lru_node` in `include/lru.h`. Layout is the C contract.
/// See `layout_matches_c`.
#[repr(C)]
pub struct lru_node {
    /// Cache key.
    pub key: u64,
    /// Value stored with the key.
    pub value: usize,
    /// Next node towards the most recently used end.
    pub next: *mut lru_node,
    /// Previous node towards the least recently used end.
    pub prev: *mut lru_node,
}

/// Mirrors `struct lru_cache`, plus a Rust-only index tail.
///
/// `index` sits after the C fields, so the C-visible prefix keeps its offsets
/// while `sizeof` no longer matches. C must not size-allocate it (only
/// `util/lru.c`'s `malloc` did, gone in Task 16a).
///
/// `nil` is self-referential: never move an `lru_cache` by value after
/// `ffi_lru_init`, or `head` / `nil.next` / `nil.prev` go stale.
#[repr(C)]
pub struct lru_cache {
    /// Total number of entries before a `put` triggers eviction.
    pub capacity: usize,
    /// Current number of entries. C reads this directly.
    pub size: usize,
    /// Sentinel node living in `nil`, with `head->next` MRU and `head->prev`
    /// LRU.
    pub head: *mut lru_node,
    /// Entry release callback, `None` when C passed `NULL`.
    pub deallocate: LruDeallocFn,
    /// Sentinel node, never read by C (`include/lru.h`: "don't access this").
    pub nil: lru_node,
    /// key -> newest node holding it. Rust-only, see the module docs.
    index: HashMap<u64, *mut lru_node>,
}

/// Insert `newnode` directly after `node`, as C's `lru_node_insert`.
///
/// # Safety
/// `node` and `newnode` are live nodes of the same cache. `node->next` is
/// non-`NULL` (only the embedded sentinel satisfies that unconditionally).
unsafe fn insert_after(node: *mut lru_node, newnode: *mut lru_node) {
    (*newnode).prev = node;
    (*newnode).next = (*node).next;
    (*(*node).next).prev = newnode;
    (*node).next = newnode;
}

/// Unlink `node` from its list, as C's `lru_delete_node` minus the sentinel
/// case (the caller refuses that input). Does not free `node`.
///
/// # Safety
/// `node` is a live, linked node that is not the sentinel.
unsafe fn unlink(node: *mut lru_node) {
    (*(*node).prev).next = (*node).next;
    (*(*node).next).prev = (*node).prev;
}

/// Evict the least recently used entry. Mirrors C's `__lru_do_evict`: unlink,
/// drop the index entry, run the callback, release the node, in that order. The
/// node is released even when the callback reports failure.
///
/// # Safety
/// `cache` is live and its list is non-empty (`cache->head->next != head`).
unsafe fn evict_one(cache: *mut lru_cache) -> c_int {
    let target = (*(*cache).head).prev;
    unlink(target);

    let key = (*target).key;
    let value = (*target).value;
    if (*cache).index.get(&key) == Some(&target) {
        (*cache).index.remove(&key);
    }

    let mut ret = 0;
    if let Some(deallocate) = (*cache).deallocate {
        ret = deallocate(key, value);
    }
    drop(Box::from_raw(target));
    ret
}

/// Evict up to `nr_evict` entries. Mirrors C's `lru_do_evict`, including the
/// early return that leaves `size` too high when the callback fails.
///
/// # Safety
/// `cache` is live.
unsafe fn evict(cache: *mut lru_cache, nr_evict: usize) -> c_int {
    for _ in 0..nr_evict {
        let head = (*cache).head;
        if (*head).next == head {
            // C would free the sentinel here. Stop instead. The accounting
            // stays as C left it (see the module docs).
            pr_debug!("eviction skipped: list is empty (size: {})", (*cache).size);
            break;
        }
        let ret = evict_one(cache);
        if ret != 0 {
            return ret;
        }
        (*cache).size -= 1;
    }
    0
}

/// Initialize a cache holding at most `capacity` entries. Returns `NULL` for a
/// zero capacity, like C.
///
/// # Safety
/// `deallocate` is `NULL` or a callback valid for the whole cache lifetime.
#[no_mangle]
pub unsafe extern "C" fn ffi_lru_init(capacity: usize, deallocate: LruDeallocFn) -> *mut lru_cache {
    if capacity == 0 {
        pr_err!("capacity is zero");
        return ptr::null_mut();
    }

    let cache = Box::into_raw(Box::new(lru_cache {
        capacity,
        size: 0,
        head: ptr::null_mut(),
        deallocate,
        nil: lru_node {
            key: u64::MAX,
            value: 0,
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
        },
        index: HashMap::new(),
    }));

    // `Box` pins `nil`'s address, so the sentinel points at itself like C's
    // `&cache->nil`. Writing through the raw pointer keeps the tag an
    // `&mut cache.nil` borrow would have disabled.
    let nil = ptr::addr_of_mut!((*cache).nil);
    (*cache).head = nil;
    (*cache).nil.next = nil;
    (*cache).nil.prev = nil;

    cache
}

/// Insert `key` / `value`, evicting the whole cache first when it is full.
/// Returns `0`, like C (the `-ENOMEM` path cannot happen here).
///
/// # Safety
/// `cache` was returned by `ffi_lru_init` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn ffi_lru_put(cache: *mut lru_cache, key: u64, value: usize) -> c_int {
    if (*cache).size >= (*cache).capacity {
        pr_debug!(
            "eviction is called (size: {}, cap: {})",
            (*cache).size,
            (*cache).capacity
        );
        // C ignores this return value, so mirror that.
        let _ = evict(cache, (*cache).capacity);
    }

    let node = Box::into_raw(Box::new(lru_node {
        key,
        value,
        next: ptr::null_mut(),
        prev: ptr::null_mut(),
    }));
    insert_after((*cache).head, node);
    (*cache).size += 1;
    (*cache).index.insert(key, node);
    0
}

/// Return the value stored under `key` and promote it to most recently used.
/// A missing key returns `0` here and `NULL` in C.
///
/// # Safety
/// `cache` was returned by `ffi_lru_init` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn ffi_lru_get(cache: *mut lru_cache, key: u64) -> usize {
    let node = match (*cache).index.get(&key) {
        Some(&node) => node,
        None => return 0,
    };

    unlink(node);
    insert_after((*cache).head, node);
    (*node).value
}

/// Release every entry, then the cache itself. Returns the last dealloc
/// status (`0` on success, and for a `NULL` cache), like C.
///
/// # Safety
/// `cache` is `NULL` or was returned by `ffi_lru_init` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn ffi_lru_free(cache: *mut lru_cache) -> c_int {
    if cache.is_null() {
        return 0;
    }

    let mut ret = 0;
    let head = (*cache).head;
    let mut node = (*head).next;
    while node != head {
        let next = (*node).next;
        if let Some(deallocate) = (*cache).deallocate {
            ret = deallocate((*node).key, (*node).value);
            if ret != 0 {
                pr_err!(
                    "deallocate failed (key: {}, value: {})",
                    (*node).key,
                    (*node).value
                );
                // C returns here, leaking this node and the rest.
                break;
            }
        }
        drop(Box::from_raw(node));
        node = next;
    }
    drop(Box::from_raw(cache));
    ret
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};
    use std::os::raw::c_int;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// `-EINVAL` as `include/errno.h` (and `util/lru.c`) use it.
    const EINVAL: c_int = 22;

    /// Per-test statics: parallel `cargo test` would race on shared ones. Keys
    /// land in a fixed-size atomic array, not a locked `Vec`, keeping the
    /// callback lock-free.
    const MAX_RECORDED: usize = 8;
    static DRAIN_CALLS: AtomicUsize = AtomicUsize::new(0);
    static DRAIN_KEYS: [AtomicU64; MAX_RECORDED] = [const { AtomicU64::new(0) }; MAX_RECORDED];

    unsafe extern "C" fn draining_dealloc(key: u64, _value: usize) -> c_int {
        let n = DRAIN_CALLS.fetch_add(1, Ordering::SeqCst);
        assert!(n < MAX_RECORDED, "recording buffer overflow");
        DRAIN_KEYS[n].store(key, Ordering::SeqCst);
        0
    }

    fn drained_keys() -> Vec<u64> {
        let n = DRAIN_CALLS.load(Ordering::SeqCst);
        assert!(n <= MAX_RECORDED, "recording buffer overflow");
        (0..n)
            .map(|i| DRAIN_KEYS[i].load(Ordering::SeqCst))
            .collect()
    }

    fn reset_drain() {
        DRAIN_CALLS.store(0, Ordering::SeqCst);
    }

    static BIGFILL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static BIGFILL_SENTINELS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn bigfill_dealloc(key: u64, _value: usize) -> c_int {
        BIGFILL_CALLS.fetch_add(1, Ordering::SeqCst);
        if key == u64::MAX {
            BIGFILL_SENTINELS.fetch_add(1, Ordering::SeqCst);
        }
        0
    }

    static FAILURE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static FAILURE_SENTINELS: AtomicUsize = AtomicUsize::new(0);
    /// Number of leading calls that report failure.
    static FAILURE_FIRST: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn fail_twice_dealloc(key: u64, _value: usize) -> c_int {
        let n = FAILURE_CALLS.fetch_add(1, Ordering::SeqCst);
        if key == u64::MAX {
            FAILURE_SENTINELS.fetch_add(1, Ordering::SeqCst);
        }
        if n < FAILURE_FIRST.load(Ordering::SeqCst) {
            EINVAL
        } else {
            0
        }
    }

    #[test]
    fn layout_matches_c() {
        assert_eq!(offset_of!(lru_node, key), 0);
        assert_eq!(offset_of!(lru_node, value), size_of::<u64>());
        assert_eq!(
            offset_of!(lru_node, next),
            size_of::<u64>() + size_of::<usize>(),
            "lru_node.next offset"
        );
        assert_eq!(
            offset_of!(lru_node, prev),
            size_of::<u64>() + 2 * size_of::<usize>(),
            "lru_node.prev offset"
        );
        assert_eq!(
            size_of::<lru_node>(),
            size_of::<u64>() + 3 * size_of::<usize>(),
            "lru_node size"
        );

        // C-visible prefix of `lru_cache`. C never reads past `nil`, and the
        // Rust-only `index` tail is intentionally not asserted against C's
        // sizeof.
        assert_eq!(offset_of!(lru_cache, capacity), 0);
        assert_eq!(offset_of!(lru_cache, size), size_of::<usize>());
        assert_eq!(offset_of!(lru_cache, head), 2 * size_of::<usize>());
        assert_eq!(offset_of!(lru_cache, deallocate), 3 * size_of::<usize>());
        assert_eq!(offset_of!(lru_cache, nil), 4 * size_of::<usize>());
    }

    #[test]
    fn init_rejects_zero_capacity_and_free_null_is_noop() {
        unsafe {
            assert!(ffi_lru_init(0, None).is_null());
            assert_eq!(ffi_lru_free(ptr::null_mut()), 0);
        }
    }

    #[test]
    fn put_get_roundtrip_and_get_missing() {
        unsafe {
            let cache = ffi_lru_init(10, None);
            assert!(!cache.is_null());
            assert_eq!((*cache).size, 0);
            assert_eq!(ffi_lru_get(cache, 1), 0, "empty cache must miss");

            for i in 1..=10u64 {
                assert_eq!(ffi_lru_put(cache, i, (i * 2) as usize), 0);
            }
            assert_eq!((*cache).size, 10, "C exposes size to callers");
            for i in 1..=10u64 {
                assert_eq!(ffi_lru_get(cache, i), (i * 2) as usize);
                assert_eq!((*cache).size, 10, "get must not resize");
            }

            // Full cache: each put evicts everything first.
            for i in 11..=20u64 {
                assert_eq!(ffi_lru_put(cache, i, (i * 2) as usize), 0);
            }
            assert_eq!(ffi_lru_get(cache, 5), 0, "old entry must be gone");
            assert_eq!(ffi_lru_get(cache, 20), 40);

            assert_eq!(ffi_lru_free(cache), 0);
        }
    }

    #[test]
    fn eviction_drains_whole_cache_when_full() {
        reset_drain();

        unsafe {
            let cache = ffi_lru_init(2, Some(draining_dealloc));
            assert_eq!(ffi_lru_put(cache, 1, 11), 0);
            assert_eq!(ffi_lru_put(cache, 2, 22), 0);
            assert_eq!((*cache).size, 2);

            // C evicts `capacity` entries, not one: both entries go, and the
            // callback sees them oldest first.
            assert_eq!(ffi_lru_put(cache, 3, 33), 0);
            assert_eq!((*cache).size, 1);
            assert_eq!(DRAIN_CALLS.load(Ordering::SeqCst), 2);
            assert_eq!(drained_keys(), vec![1, 2]);
            assert_eq!(ffi_lru_get(cache, 1), 0);
            assert_eq!(ffi_lru_get(cache, 2), 0);
            assert_eq!(ffi_lru_get(cache, 3), 33);

            assert_eq!(ffi_lru_free(cache), 0);
            assert_eq!(DRAIN_CALLS.load(Ordering::SeqCst), 3);
        }
    }

    #[test]
    fn big_fill_keeps_only_the_newest_capacity_entries() {
        // 1024 entries take nine minutes under Miri's interpreter. The
        // eviction cycle count is what matters, so shrink the cache under
        // Miri and keep all 99 rounds.
        #[cfg(not(miri))]
        const CAPACITY: usize = 1024;
        #[cfg(miri)]
        const CAPACITY: usize = 32;
        const TOTAL: usize = CAPACITY * 100;

        BIGFILL_CALLS.store(0, Ordering::SeqCst);
        BIGFILL_SENTINELS.store(0, Ordering::SeqCst);

        unsafe {
            let cache = ffi_lru_init(CAPACITY, Some(bigfill_dealloc));
            for i in 0..TOTAL as u64 {
                assert_eq!(ffi_lru_put(cache, i, i as usize), 0);
            }
            assert_eq!((*cache).size, CAPACITY);

            for i in 0..TOTAL as u64 {
                let value = ffi_lru_get(cache, i);
                if i < (TOTAL - CAPACITY) as u64 {
                    assert_eq!(value, 0, "key {i} should have been evicted");
                } else {
                    assert_eq!(value, i as usize, "key {i} should be resident");
                }
            }

            assert_eq!(BIGFILL_CALLS.load(Ordering::SeqCst), TOTAL - CAPACITY);
            assert_eq!(BIGFILL_SENTINELS.load(Ordering::SeqCst), 0);
            assert_eq!(ffi_lru_free(cache), 0);
        }
    }

    #[test]
    fn duplicate_keys_keep_c_behaviour() {
        // C inserts a second node for a repeated key. `get` returns the newest
        // and eviction takes the older first. No dealloc callback, so no shared
        // state with the recording test.
        unsafe {
            let cache = ffi_lru_init(3, None);
            assert_eq!(ffi_lru_put(cache, 7, 10), 0);
            assert_eq!(ffi_lru_put(cache, 7, 20), 0);
            assert_eq!((*cache).size, 2, "C counts both nodes");
            assert_eq!(ffi_lru_get(cache, 7), 20, "newest value wins");

            assert_eq!(ffi_lru_put(cache, 8, 80), 0);
            assert_eq!(ffi_lru_put(cache, 9, 90), 0, "drains the cache");

            assert_eq!(ffi_lru_get(cache, 7), 0, "both duplicates evicted");
            assert_eq!(ffi_lru_get(cache, 8), 0);
            assert_eq!(ffi_lru_get(cache, 9), 90);
            assert_eq!((*cache).size, 1);

            assert_eq!(ffi_lru_free(cache), 0);
        }
    }

    #[test]
    fn eviction_on_desynced_size_does_not_free_the_sentinel() {
        // Two failing callbacks leave `size` ahead of the list, as C's early
        // return does. The next full `put` runs out of real nodes. C would
        // unlink and free the sentinel, so the port stops instead.
        FAILURE_CALLS.store(0, Ordering::SeqCst);
        FAILURE_SENTINELS.store(0, Ordering::SeqCst);
        FAILURE_FIRST.store(2, Ordering::SeqCst);

        unsafe {
            let cache = ffi_lru_init(2, Some(fail_twice_dealloc));
            for i in 1..=6u64 {
                assert_eq!(ffi_lru_put(cache, i, i as usize), 0, "put {i}");
            }
            assert_eq!(
                FAILURE_SENTINELS.load(Ordering::SeqCst),
                0,
                "the sentinel must never reach the dealloc callback"
            );
            assert_eq!((*cache).size, 3, "size accounting follows C");
            assert_eq!(ffi_lru_get(cache, 6), 6);
            assert_eq!(ffi_lru_get(cache, 5), 0);

            assert_eq!(ffi_lru_free(cache), 0);
        }
    }
}
