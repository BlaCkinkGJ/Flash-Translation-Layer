//! Page-level address mapping.
//!
//! [`get_free_page`] hands out a physical page for the next write using the
//! round-robin cursor and first-zero-bit scan. [`update_map`] writes one L2P
//! entry. Both work on [`PageFtl`] and the safe [`crate::device`] layer.

use std::io;

use crate::bits;
use crate::device::device_address;
use crate::ftl::page::PageFtl;
use crate::{pr_err, pr_warn};

/// Pick the next free physical page.
///
/// Starts at `pgftl.alloc_segnum`, walks every segment once skipping bad
/// segments and segments with no free pages. In the chosen segment it tries
/// the cached `next_free_page` first without touching the bitmap, then falls
/// back to `find_first_zero_bit` from the cursor and wraps once to find a hole
/// below it. It marks the page used, decrements `nr_free_pages`, increments
/// `nr_valid_pages`, advances the segment cursor and advances `alloc_segnum`.
pub fn get_free_page(pgftl: &mut PageFtl) -> Option<device_address> {
    if pgftl.segments.is_empty() {
        pr_err!("fatal error detected: segment array is NULL");
        return None;
    }

    let nr_segments = pgftl.user_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();

    (0..nr_segments)
        .find_map(|offset| {
            let segnum = (pgftl.alloc_segnum as usize + offset) % nr_segments;
            if pgftl.dev().is_bad_segment(segnum) {
                return None;
            }

            let nr_free_pages = pgftl.segments[segnum].free_pages();
            if nr_free_pages == 0 {
                return None;
            }
            pgftl.alloc_segnum = segnum as u64;

            let segment = &mut pgftl.segments[segnum];
            let cursor = segment.next_free_page;
            let page = if cursor < pages_per_segment && !segment.use_bit(cursor as u64) {
                cursor as u64
            } else {
                let start = if cursor < pages_per_segment {
                    cursor as u64
                } else {
                    0
                };
                let found = bits::find_first_zero_bit(
                    &segment.use_bits,
                    pages_per_segment as u64,
                    start,
                );
                if found != bits::BITS_NOT_FOUND || start == 0 {
                    found
                } else {
                    bits::find_first_zero_bit(
                        &segment.use_bits,
                        pages_per_segment as u64,
                        0,
                    )
                }
            };
            if page == bits::BITS_NOT_FOUND {
                pr_warn!(
                    "nr_free_pages and use_bits bitmap are not synchronized(nr_free_pages: {}, page: {})",
                    nr_free_pages,
                    page
                );
                return None;
            }

            let paddr = device_address::from_segment_page(segnum as u16, page as u32);
            segment.set_use_bit(page);
            segment.nr_free_pages -= 1;
            segment.nr_valid_pages += 1;
            let next = page as usize + 1;
            segment.next_free_page = if next < pages_per_segment { next } else { 0 };
            Some(paddr)
        })
        .or_else(|| {
            pr_err!("cannot find the free page in the device");
            None
        })
}

/// Store `ppn` for the logical page holding `sector`.
///
/// # Errors
/// Returns `EINVAL` when the logical page number would run past the L2P table.
pub fn update_map(pgftl: &mut PageFtl, sector: usize, ppn: u32) -> io::Result<()> {
    let lpn = pgftl.lpn(sector) as u64;
    let map_size = pgftl.map_entries() as u64;
    if lpn >= map_size {
        pr_err!(
            "lpn value overflow detected (max: {}, cur: {})",
            map_size,
            lpn
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    pgftl.trans_map[lpn as usize] = ppn;
    pgftl.cache.borrow_mut().invalidate(lpn as usize);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{
        ramdisk::Ramdisk, Device, Geometry, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS,
        DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
    };
    use crate::ftl::page::PageFtlSegment;

    const NR_SEGMENTS: usize = 3;
    const PAGES_PER_SEGMENT: usize = 16;

    struct Fixture {
        pgftl: PageFtl,
    }

    impl Fixture {
        fn new() -> Self {
            let dev = Device::new(Ramdisk::new());
            let mut pgftl = PageFtl::new();
            pgftl.install_device(dev);
            pgftl.dev_mut().board_mut().set_geometry(Geometry {
                nr_bus: 2,
                nr_chips: 2,
                nr_blocks: NR_SEGMENTS,
                pages_per_block: 4,
                page_size: DEVICE_PAGE_SIZE,
            });
            assert!(pgftl.dev_mut().board_mut().allocate_badseg_bitmap());
            let entries = pgftl.dev().total_size() / DEVICE_PAGE_SIZE + 1;
            pgftl.trans_map = vec![PADDR_EMPTY; entries];
            pgftl.segments = (0..NR_SEGMENTS)
                .map(|_| PageFtlSegment::new(vec![0u64; 1], PAGES_PER_SEGMENT as i32))
                .collect();
            Self { pgftl }
        }

        fn set_free(&mut self, segnum: usize, n: i32) {
            self.pgftl.segments[segnum].nr_free_pages = n;
        }

        fn free(&self, segnum: usize) -> i32 {
            self.pgftl.segments[segnum].free_pages()
        }
    }

    #[test]
    fn round_robin_walks_segments_in_order() {
        let mut f = Fixture::new();
        for segnum in 0..NR_SEGMENTS {
            f.set_free(segnum, 1);
        }

        let first = get_free_page(&mut f.pgftl).expect("segment 0 has one free page");
        assert_eq!(first, device_address::new(0, 0, 0, 0));
        assert_eq!(f.pgftl.alloc_segnum, 0);
        assert_eq!(f.free(0), 0);

        let second = get_free_page(&mut f.pgftl).expect("segment 1 has one free page");
        assert_eq!(second.block(), 1);
        assert_eq!(
            second.lpn,
            1 << (DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS + DEVICE_NR_PAGES_BITS)
        );
        assert_eq!(f.pgftl.alloc_segnum, 1);

        let third = get_free_page(&mut f.pgftl).expect("segment 2 has one free page");
        assert_eq!(third.block(), 2);
        assert_eq!(f.pgftl.alloc_segnum, 2);
        assert_eq!(get_free_page(&mut f.pgftl), None);
    }

    #[test]
    fn first_zero_bit_picks_lowest_free_page() {
        let mut f = Fixture::new();
        f.set_free(0, 2);
        for segnum in 1..NR_SEGMENTS {
            f.set_free(segnum, 0);
        }
        bits::set_bit(&mut f.pgftl.segments[0].use_bits, 0);
        bits::set_bit(&mut f.pgftl.segments[0].use_bits, 1);

        let addr = get_free_page(&mut f.pgftl).expect("segment 0 has a free page");
        assert_eq!(addr.block(), 0);
        assert_eq!(addr.segment_page(), 2);
        assert_eq!(f.free(0), 1);
        assert_eq!(f.pgftl.segments[0].nr_valid_pages, 1);
        assert!(f.pgftl.segments[0].use_bit(2));
    }

    #[test]
    fn sequential_allocation_uses_the_cursor_without_scanning() {
        let mut f = Fixture::new();
        for segnum in 1..NR_SEGMENTS {
            f.set_free(segnum, 0);
        }
        f.set_free(0, 2);
        bits::set_bit(&mut f.pgftl.segments[0].use_bits, 1);
        bits::set_bit(&mut f.pgftl.segments[0].use_bits, 3);
        f.pgftl.segments[0].next_free_page = 2;

        let addr = get_free_page(&mut f.pgftl).expect("cursor page is free");
        assert_eq!(addr.block(), 0);
        assert_eq!(addr.segment_page(), 2);
        assert_eq!(f.pgftl.segments[0].next_free_page, 3);
        assert_eq!(f.free(0), 1);
        assert!(
            !f.pgftl.segments[0].use_bit(0),
            "the lower hole stays free when the cursor page is available"
        );
    }

    #[test]
    fn fallback_scan_fills_a_hole_below_the_cursor() {
        let mut f = Fixture::new();
        for segnum in 1..NR_SEGMENTS {
            f.set_free(segnum, 0);
        }
        for bit in 0..PAGES_PER_SEGMENT as u64 {
            bits::set_bit(&mut f.pgftl.segments[0].use_bits, bit);
        }
        bits::reset_bit(&mut f.pgftl.segments[0].use_bits, 1);
        f.pgftl.segments[0].nr_free_pages = 1;
        f.pgftl.segments[0].next_free_page = 3;

        let addr = get_free_page(&mut f.pgftl).expect("the hole is allocatable");
        assert_eq!(addr.block(), 0);
        assert_eq!(addr.segment_page(), 1);
        assert!(f.pgftl.segments[0].use_bit(1));
        assert_eq!(f.free(0), 0);
        assert_eq!(f.pgftl.segments[0].next_free_page, 2);
    }

    #[test]
    fn segment_reset_rewinds_the_cursor() {
        let mut f = Fixture::new();
        for segnum in 1..NR_SEGMENTS {
            f.set_free(segnum, 0);
        }
        f.set_free(0, 3);
        let first = get_free_page(&mut f.pgftl).expect("first page");
        assert_eq!(first.segment_page(), 0);
        assert_eq!(f.pgftl.segments[0].next_free_page, 1);

        crate::ftl::page::core::segment_data_init(&mut f.pgftl, 0);
        assert_eq!(f.pgftl.segments[0].next_free_page, 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        let after = get_free_page(&mut f.pgftl).expect("reset segment allocates page 0");
        assert_eq!(after.segment_page(), 0);
    }

    #[test]
    fn bad_segments_are_skipped() {
        let mut f = Fixture::new();
        for segnum in 0..NR_SEGMENTS {
            f.set_free(segnum, 1);
        }
        f.pgftl.dev_mut().board_mut().mark_bad_segment(0);

        let addr = get_free_page(&mut f.pgftl).expect("segment 1 has a free page");
        assert_eq!(addr.block(), 1);
        assert_eq!(f.pgftl.alloc_segnum, 1);
    }

    #[test]
    fn update_map_writes_in_range_and_rejects_overflow() {
        let mut f = Fixture::new();
        assert!(update_map(&mut f.pgftl, 7, 0xabcd).is_ok());
        assert_eq!(f.pgftl.trans_map[0], 0xabcd);
        assert!(update_map(&mut f.pgftl, DEVICE_PAGE_SIZE + 3, 0x1234).is_ok());
        assert_eq!(f.pgftl.trans_map[1], 0x1234);

        let last = f.pgftl.trans_map.len() - 1;
        let overflow = (last + 1) * DEVICE_PAGE_SIZE;
        let err = update_map(&mut f.pgftl, overflow, 1).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn bitmap_desync_retries_to_next_segment() {
        let mut f = Fixture::new();
        for segnum in 0..NR_SEGMENTS {
            f.set_free(segnum, 1);
        }
        for bit in 0..PAGES_PER_SEGMENT as u64 {
            bits::set_bit(&mut f.pgftl.segments[0].use_bits, bit);
        }
        let addr = get_free_page(&mut f.pgftl).expect("segment 1 has a free page");
        assert_eq!(addr.block(), 1);
        assert_eq!(f.pgftl.alloc_segnum, 1);
        assert_eq!(f.free(0), 1);
    }

    #[test]
    fn zero_page_segments_report_no_free_page() {
        let mut f = Fixture::new();
        f.pgftl.dev_mut().board_mut().set_geometry(Geometry {
            nr_bus: 2,
            nr_chips: 2,
            nr_blocks: NR_SEGMENTS,
            pages_per_block: 0,
            page_size: DEVICE_PAGE_SIZE,
        });
        assert_eq!(get_free_page(&mut f.pgftl), None);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.pgftl.segments[0].nr_valid_pages, 0);
    }
}
