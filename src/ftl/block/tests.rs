//! Behavioral tests for the block FTL.

use crate::bits;
use crate::device::{DeviceModule, PADDR_EMPTY};
use crate::ftl::block;
use crate::ftl::block::test_support::{BlockFixture, TestConfig};
use crate::ftl::block::{SegmentKind, BLOCK_FTL_IOCTL_TRIM};
use crate::ftl::Ftl;
use crate::module::{self, BLOCK_FTL_MODULE};

const PAGE: usize = 64;

fn errno(error: &anyhow::Error) -> Option<i32> {
    block::optional_errno(error)
}

fn page(byte: u8) -> Vec<u8> {
    vec![byte; PAGE]
}

fn read_page(fixture: &mut BlockFixture, lbn: usize, offset: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; PAGE];
    let pages_per_segment = fixture.ftl.pages_per_segment();
    let sector = (lbn * pages_per_segment + offset) * PAGE;
    assert_eq!(fixture.read_at(sector, &mut buffer).unwrap(), PAGE);
    buffer
}

/// Fill a log block, merge it into a data block, then fill the replacement log
/// block. The resulting state has data pages `C1`/`D1` in a data block and a
/// full active log block for LBN 0.
fn setup_full_log_over_data(fixture: &mut BlockFixture) {
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.write_at(PAGE, &page(0xB1)).unwrap();
    fixture.write_at(0, &page(0xC1)).unwrap();
    fixture.write_at(PAGE, &page(0xD1)).unwrap();
}

#[test]
fn flush_reaches_the_backend_and_marks_a_failed_journal_broken() {
    let mut fixture = BlockFixture::new(64, 2);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(Ftl::flush(&mut fixture.ftl), 0);

    fixture.fail_flush_in(0);
    assert_eq!(Ftl::flush(&mut fixture.ftl), -libc::EIO);

    #[cfg(not(feature = "no-journal"))]
    {
        let error = fixture.write_at(0, &page(1)).unwrap_err();
        assert_eq!(errno(&error), Some(libc::EIO));
    }

    #[cfg(feature = "no-journal")]
    assert_eq!(fixture.write_at(0, &page(1)).unwrap(), PAGE);
}

#[test]
fn open_derives_the_space_split_and_closes_cleanly() {
    let mut fixture = BlockFixture::new(64, 2);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(fixture.ftl.logical_blocks(), 55);
    assert_eq!(fixture.ftl.max_log_blocks(), 8);
    assert_eq!(fixture.ftl.capacity(), 55 * 2 * PAGE);
    assert_eq!(fixture.ftl.block_map.len(), 55);
    assert_eq!(fixture.ftl.log_of.len(), 55);
    assert_eq!(fixture.ftl.log_blocks.len(), 8);
    assert_eq!(fixture.ftl.segments.len(), 64);
    assert_eq!(fixture.ftl.free_segments.len(), 64);
    assert!(fixture
        .ftl
        .segments
        .iter()
        .all(|kind| *kind == SegmentKind::Free));
    assert!(fixture
        .ftl
        .block_map
        .iter()
        .all(|entry| *entry == PADDR_EMPTY));
    assert!(fixture.ftl.log_of.iter().all(|entry| *entry == PADDR_EMPTY));
    assert!(fixture.ftl.log_blocks.iter().all(|log_block| {
        log_block.page_map.len() == 2
            && log_block.page_map.iter().all(|entry| *entry == PADDR_EMPTY)
    }));

    assert_eq!(fixture.close(), 0);
    assert!(fixture.ftl.block_map.is_empty());
    assert!(fixture.ftl.segments.is_empty());
    assert!(fixture.ftl.free_segments.is_empty());
    assert_eq!(fixture.ftl.capacity(), 0);
}

#[test]
fn open_rejects_small_geometry_and_bad_segments_reduce_usable_space() {
    let mut too_small = BlockFixture::new(2, 2);
    assert_eq!(too_small.open(None), -libc::EINVAL);
    assert!(too_small.ftl.block_map.is_empty());
    assert!(too_small.ftl.segments.is_empty());
    assert_eq!(too_small.ftl.dev().board().badseg_bitmap_len(), 0);

    let mut with_bad = BlockFixture::with_config(TestConfig::new(4, 2).bad_segment(3));
    assert_eq!(with_bad.open(None), 0);
    assert_eq!(with_bad.ftl.logical_blocks(), 1);
    assert_eq!(with_bad.ftl.max_log_blocks(), 1);
    assert_eq!(with_bad.ftl.capacity(), 2 * PAGE);
    assert_eq!(with_bad.ftl.segments[3], SegmentKind::Bad);
    assert_eq!(with_bad.ftl.free_segments.len(), 3);
    assert!(!with_bad.ftl.free_segments.contains(&3));
    assert_eq!(with_bad.close(), 0);
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn open_rejects_pages_smaller_than_journal_headers() {
    let mut fixture = BlockFixture::with_config(TestConfig {
        nr_segments: 4,
        pages_per_segment: 2,
        page_size: 32,
        bad_segments: Vec::new(),
    });
    assert_eq!(fixture.open(None), -libc::EINVAL);
}

#[test]
fn unmapped_reads_zero_and_cross_block_transfers_match_a_reference_model() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    let capacity = fixture.ftl.capacity();
    assert_eq!(capacity, 256);

    let mut zeros = vec![0xffu8; 5];
    assert_eq!(fixture.read_at(63, &mut zeros).unwrap(), 5);
    assert!(zeros.iter().all(|byte| *byte == 0));

    let data: Vec<u8> = (0..200u16).map(|index| (index % 251) as u8).collect();
    assert_eq!(fixture.write_at(30, &data).unwrap(), 200);

    let mut model = vec![0u8; capacity];
    model[30..230].copy_from_slice(&data);

    let mut whole = vec![0xaau8; capacity];
    assert_eq!(fixture.read_at(0, &mut whole).unwrap(), capacity);
    assert_eq!(whole, model);

    let mut middle = vec![0u8; 170];
    assert_eq!(fixture.read_at(45, &mut middle).unwrap(), 170);
    assert_eq!(middle, model[45..215]);
}

#[test]
fn out_of_capacity_ranges_return_einval_before_any_device_write() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    let capacity = fixture.ftl.capacity();
    let writes_before = fixture.writes();

    let mut one = [1u8; 1];
    assert_eq!(
        errno(&fixture.write_at(capacity + 1, &one).unwrap_err()),
        Some(libc::EINVAL)
    );
    assert_eq!(
        errno(&fixture.write_at(capacity - 1, &[1u8; 2]).unwrap_err()),
        Some(libc::EINVAL)
    );
    assert_eq!(
        errno(&fixture.write_at(usize::MAX, &one).unwrap_err()),
        Some(libc::EINVAL)
    );
    assert_eq!(
        errno(&fixture.read_at(capacity, &mut one).unwrap_err()),
        Some(libc::EINVAL)
    );
    assert_eq!(
        errno(&fixture.read_at(capacity - 1, &mut [0u8; 2]).unwrap_err()),
        Some(libc::EINVAL)
    );
    assert_eq!(fixture.writes(), writes_before);
    assert_eq!(fixture.write_at(capacity, &[]).unwrap(), 0);
    let mut empty = [0u8; 0];
    assert_eq!(fixture.read_at(capacity, &mut empty).unwrap(), 0);
}

#[test]
fn repeated_overwrites_reuse_a_log_block_and_ignore_stale_log_pages_on_merge() {
    let mut fixture = BlockFixture::new(4, 4);
    assert_eq!(fixture.open(None), 0);

    assert_eq!(fixture.write_at(0, &page(0x11)).unwrap(), PAGE);
    assert_eq!(fixture.write_at(PAGE, &page(0x22)).unwrap(), PAGE);
    assert_eq!(fixture.write_at(2 * PAGE, &page(0x33)).unwrap(), PAGE);
    assert_eq!(fixture.write_at(3 * PAGE, &page(0x44)).unwrap(), PAGE);
    assert_eq!(fixture.writes(), 4);
    assert_eq!(fixture.ftl.log_blocks[0].next_page, 4);

    assert_eq!(fixture.write_at(0, &page(0x55)).unwrap(), PAGE);
    assert_eq!(fixture.writes(), 9);
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x55));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0x22));
    assert_eq!(read_page(&mut fixture, 0, 2), page(0x33));
    assert_eq!(read_page(&mut fixture, 0, 3), page(0x44));

    let active_slot = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[active_slot].next_page, 1);
    assert_eq!(fixture.write_at(0, &page(0x66)).unwrap(), PAGE);
    assert_eq!(fixture.write_at(0, &page(0x77)).unwrap(), PAGE);
    assert_eq!(fixture.write_at(0, &page(0x88)).unwrap(), PAGE);
    assert_eq!(fixture.ftl.log_blocks[active_slot].next_page, 4);

    assert_eq!(fixture.write_at(PAGE, &page(0x99)).unwrap(), PAGE);
    assert_eq!(fixture.writes(), 17);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x88));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0x99));
    assert_eq!(read_page(&mut fixture, 0, 2), page(0x33));
    assert_eq!(read_page(&mut fixture, 0, 3), page(0x44));
}

#[test]
fn trim_merges_every_active_log_block() {
    let mut fixture = BlockFixture::new(16, 2);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(fixture.ftl.max_log_blocks(), 2);

    let block = fixture.ftl.segment_size();
    fixture.write_at(0, &page(0xA0)).unwrap();
    fixture.write_at(block, &page(0xB1)).unwrap();
    assert_eq!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(fixture.ftl.block_map[1], PADDR_EMPTY);

    fixture.trim().unwrap();
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_ne!(fixture.ftl.block_map[1], PADDR_EMPTY);
    assert!(fixture
        .ftl
        .log_blocks
        .iter()
        .all(|log_block| log_block.owner == PADDR_EMPTY && log_block.pbn == PADDR_EMPTY));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA0));
    assert_eq!(read_page(&mut fixture, 1, 0), page(0xB1));
}

#[test]
fn trim_continues_other_logs_after_an_erase_failure() {
    let mut fixture = BlockFixture::new(16, 2);
    assert_eq!(fixture.open(None), 0);
    let block = fixture.ftl.segment_size();
    fixture.write_at(0, &page(0x1a)).unwrap();
    fixture.write_at(block, &page(0x2b)).unwrap();
    let first_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;
    let second_log = fixture.ftl.log_blocks[fixture.ftl.log_of[1] as usize].pbn;

    fixture.fail_erase_in(0);
    let err = fixture.trim().unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_ne!(fixture.ftl.block_map[1], PADDR_EMPTY);
    assert!(fixture
        .ftl
        .log_blocks
        .iter()
        .all(|log_block| log_block.owner == PADDR_EMPTY && log_block.pbn == PADDR_EMPTY));
    assert_eq!(
        fixture.ftl.segments[first_log as usize],
        SegmentKind::Quarantined
    );
    assert_eq!(fixture.ftl.segments[second_log as usize], SegmentKind::Free);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x1a));
    assert_eq!(read_page(&mut fixture, 1, 0), page(0x2b));
}

#[test]
fn pool_pressure_merges_the_oldest_active_log_block() {
    let mut fixture = BlockFixture::new(16, 2);
    assert_eq!(fixture.open(None), 0);

    let block = fixture.ftl.segment_size();
    fixture.write_at(0, &page(0x10)).unwrap();
    fixture.write_at(block, &page(0x20)).unwrap();
    fixture.write_at(2 * block, &page(0x30)).unwrap();

    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(fixture.ftl.block_map[1], PADDR_EMPTY);
    assert_eq!(fixture.ftl.block_map[2], PADDR_EMPTY);
    assert_eq!(fixture.ftl.log_of[0], PADDR_EMPTY);
    assert_ne!(fixture.ftl.log_of[1], PADDR_EMPTY);
    assert_ne!(fixture.ftl.log_of[2], PADDR_EMPTY);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x10));
    assert_eq!(read_page(&mut fixture, 1, 0), page(0x20));
    assert_eq!(read_page(&mut fixture, 2, 0), page(0x30));
}

#[test]
fn log_program_failure_keeps_the_previous_log_mapping() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    let log_block = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 1);
    assert_eq!(fixture.ftl.log_blocks[log_block].page_map[0], 0);

    fixture.fail_write_in(0);
    let err = fixture.write_at(0, &page(0xB1)).unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);
    assert_eq!(fixture.ftl.log_blocks[log_block].page_map[0], 0);
    assert_eq!(fixture.writes(), 1);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
}

#[test]
fn retry_after_failed_log_program_appends_to_the_next_page() {
    let mut fixture = BlockFixture::new(4, 3);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    let log_block = fixture.ftl.log_of[0] as usize;
    fixture.fail_write_in(0);
    assert_eq!(
        errno(&fixture.write_at(0, &page(0xB1)).unwrap_err()),
        Some(libc::EIO)
    );
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);
    assert_eq!(fixture.ftl.log_blocks[log_block].page_map[0], 0);
    fixture.write_at(0, &page(0xC1)).unwrap();
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 3);
    assert_eq!(fixture.ftl.log_blocks[log_block].page_map[0], 2);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
}

#[test]
fn merge_program_failure_rolls_back_the_target_and_keeps_log_data() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.write_at(PAGE, &page(0xB1)).unwrap();
    let log_block = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);

    fixture.fail_write_in(0);
    let err = fixture.write_at(0, &page(0xC1)).unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert_eq!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(fixture.ftl.log_of[0] as usize, log_block);
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);
    assert_eq!(fixture.writes(), 2);
    assert_eq!(fixture.erases(), 1);
    assert_eq!(fixture.ftl.free_segments.len(), 3);
    assert!(fixture.ftl.quarantine.iter().all(|word| *word == 0));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0xB1));
}

#[test]
fn data_erase_failure_quarantines_the_old_data_segment() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    setup_full_log_over_data(&mut fixture);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0xD1));

    let old_data = fixture.ftl.block_map[0];
    let old_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;
    assert_ne!(old_data, PADDR_EMPTY);
    assert_ne!(old_log, PADDR_EMPTY);

    fixture.fail_erase_in(0);
    let err = fixture.write_at(0, &page(0xE1)).unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_ne!(fixture.ftl.block_map[0], old_data);
    assert_ne!(fixture.ftl.block_map[0], old_log);
    assert_eq!(
        fixture.ftl.segments[old_data as usize],
        SegmentKind::Quarantined
    );
    assert_eq!(fixture.ftl.segments[old_log as usize], SegmentKind::Free);
    assert!(bits::get_bit(&fixture.ftl.quarantine, old_data as u64));
    assert!(!bits::get_bit(&fixture.ftl.quarantine, old_log as u64));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0xD1));
}

#[test]
fn log_erase_failure_quarantines_the_old_log_segment() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    setup_full_log_over_data(&mut fixture);
    let old_data = fixture.ftl.block_map[0];
    let old_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;

    fixture.fail_erase_in(1);
    let err = fixture.write_at(0, &page(0xE1)).unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert_eq!(fixture.ftl.segments[old_data as usize], SegmentKind::Free);
    assert_eq!(
        fixture.ftl.segments[old_log as usize],
        SegmentKind::Quarantined
    );
    assert!(!bits::get_bit(&fixture.ftl.quarantine, old_data as u64));
    assert!(bits::get_bit(&fixture.ftl.quarantine, old_log as u64));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0xD1));
}

#[test]
fn exhausted_free_pool_after_quarantines_returns_enospc() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    setup_full_log_over_data(&mut fixture);

    let first_data = fixture.ftl.block_map[0];
    let first_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;
    fixture.fail_erase_in(0);
    assert!(fixture.write_at(0, &page(0xE1)).is_err());
    assert_eq!(
        fixture.ftl.segments[first_data as usize],
        SegmentKind::Quarantined
    );
    assert_eq!(fixture.ftl.segments[first_log as usize], SegmentKind::Free);

    fixture.write_at(0, &page(0xF1)).unwrap();
    fixture.write_at(PAGE, &page(0x12)).unwrap();
    let second_data = fixture.ftl.block_map[0];
    let second_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;
    fixture.fail_erase_in(0);
    assert!(fixture.write_at(0, &page(0x34)).is_err());
    assert_eq!(
        fixture.ftl.segments[second_data as usize],
        SegmentKind::Quarantined
    );
    assert_eq!(fixture.ftl.segments[second_log as usize], SegmentKind::Free);

    fixture.write_at(0, &page(0x56)).unwrap();
    fixture.write_at(PAGE, &page(0x78)).unwrap();
    assert!(fixture.ftl.free_segments.is_empty());
    let err = fixture.write_at(0, &page(0x9A)).unwrap_err();
    assert_eq!(errno(&err), Some(libc::ENOSPC));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x56));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0x78));
}

#[test]
fn block_ftl_trait_transfers_bytes_validates_flags_and_trims() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(
        Ftl::open(&mut *fixture.ftl, None, libc::O_CREAT | libc::O_RDWR),
        0
    );
    let mut payload: Vec<u8> = (0..150u8).collect();
    assert_eq!(
        Ftl::write(&mut *fixture.ftl, &mut payload, 10),
        payload.len() as isize
    );
    let mut buffer = vec![0u8; payload.len()];
    assert_eq!(
        Ftl::read(&*fixture.ftl, &mut buffer, 10),
        payload.len() as isize
    );
    assert_eq!(buffer, payload);
    assert_eq!(
        Ftl::ioctl(&mut *fixture.ftl, BLOCK_FTL_IOCTL_TRIM as u32),
        0
    );
    assert_eq!(
        Ftl::ioctl(&mut *fixture.ftl, (BLOCK_FTL_IOCTL_TRIM + 7) as u32),
        -libc::EINVAL
    );
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(Ftl::close(&mut *fixture.ftl), 0);
}

#[test]
fn open_flags_guard_reads_and_writes() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(
        Ftl::open(&mut *fixture.ftl, None, libc::O_CREAT | libc::O_RDONLY),
        0
    );
    let mut byte = [0u8; 1];
    assert_eq!(
        Ftl::write(&mut *fixture.ftl, &mut byte, 0),
        -libc::EINVAL as isize
    );
    assert_eq!(Ftl::read(&*fixture.ftl, &mut byte, 0), 1);
    assert_eq!(Ftl::close(&mut *fixture.ftl), 0);

    assert_eq!(
        Ftl::open(&mut *fixture.ftl, None, libc::O_CREAT | libc::O_WRONLY),
        0
    );
    assert_eq!(
        Ftl::read(&*fixture.ftl, &mut byte, 0),
        -libc::EINVAL as isize
    );
    assert_eq!(Ftl::write(&mut *fixture.ftl, &mut byte, 0), 1);
    assert_eq!(Ftl::close(&mut *fixture.ftl), 0);
}

#[test]
fn block_module_dispatch_builds_a_working_handle() {
    let mut handle = module::init(BLOCK_FTL_MODULE, DeviceModule::Ramdisk as u64)
        .expect("block FTL module init");
    assert_eq!(handle.total_size(), Some(0));
    assert_eq!(handle.open(None, libc::O_CREAT | libc::O_RDWR), 0);
    let mut byte = [0x5au8; 1];
    assert_eq!(handle.write(&mut byte, 0), 1);
    assert_eq!(handle.read(&mut byte, 0), 1);
    assert_eq!(byte[0], 0x5a);
    assert_eq!(handle.close(), 0);
    assert_eq!(handle.teardown(), 0);
}

#[test]
fn module_factory_rejects_unknown_device_modules() {
    assert_eq!(
        module::init(BLOCK_FTL_MODULE, u64::MAX).err(),
        Some(-libc::EINVAL)
    );
    assert_eq!(
        module::init(crate::module::MODULE_COUNT as i32, 0).err(),
        Some(-libc::EINVAL)
    );
    assert_eq!(module::init(-1, 0).err(), Some(-libc::EINVAL));
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn clean_close_checkpoint_reopen_preserves_data_log_and_quarantine() {
    let mut fixture = BlockFixture::new(8, 2);
    assert_eq!(fixture.open(None), 0);
    setup_full_log_over_data(&mut fixture);
    let old_data = fixture.ftl.block_map[0];
    fixture.fail_erase_in(0);
    assert!(fixture.write_at(0, &page(0xE1)).is_err());
    assert_eq!(
        fixture.ftl.segments[old_data as usize],
        SegmentKind::Quarantined
    );
    fixture
        .write_at(fixture.ftl.segment_size(), &page(0xF1))
        .unwrap();

    assert_eq!(fixture.close(), 0);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(
        fixture.ftl.segments[old_data as usize],
        SegmentKind::Quarantined
    );
    assert!(bits::get_bit(&fixture.ftl.quarantine, old_data as u64));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0xD1));
    let lbn1_base = fixture.ftl.segment_size();
    let mut buffer = vec![0u8; PAGE];
    assert_eq!(fixture.read_at(lbn1_base, &mut buffer).unwrap(), PAGE);
    assert_eq!(buffer, page(0xF1));
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn unclean_reopen_recovers_acknowledged_log_and_merge_updates() {
    let mut fixture = BlockFixture::new(8, 3);
    assert_eq!(fixture.open(None), 0);
    let block = fixture.ftl.segment_size();
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.write_at(block, &page(0xB1)).unwrap();
    fixture.write_at(0, &page(0xC1)).unwrap();
    fixture.write_at(block, &page(0xD1)).unwrap();

    assert_eq!(fixture.open(None), 0);
    let mut first = vec![0u8; PAGE];
    let mut second = vec![0u8; PAGE];
    assert_eq!(fixture.read_at(0, &mut first).unwrap(), PAGE);
    assert_eq!(fixture.read_at(block, &mut second).unwrap(), PAGE);
    assert_eq!(first, page(0xC1));
    assert_eq!(second, page(0xD1));
    assert!(fixture
        .ftl
        .journal
        .as_ref()
        .is_some_and(|journal| journal.dirty));
    assert!(fixture.meta_writes() > 0);
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn unclean_reopen_after_failed_log_program_skips_the_claimed_page() {
    let mut fixture = BlockFixture::new(4, 3);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.fail_write_in(0);
    assert_eq!(
        errno(&fixture.write_at(0, &page(0xB1)).unwrap_err()),
        Some(libc::EIO)
    );
    let log_block = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);

    assert_eq!(fixture.open(None), 0);
    let log_block = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[log_block].next_page, 2);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
    fixture.write_at(0, &page(0xC1)).unwrap();
    assert_eq!(fixture.ftl.log_blocks[log_block].page_map[0], 2);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn corrupt_checkpoint_fails_open_instead_of_starting_empty() {
    let mut fixture = BlockFixture::new(8, 2);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    let total = fixture.ftl.dev().nr_segments();
    let pages = fixture.ftl.pages_per_segment();
    let page_size = fixture.ftl.page_size();
    let layout = crate::ftl::block::journal::layout_for(total, pages, page_size).unwrap();
    let user = layout.user_segments;
    let (max_log_blocks, logical) = block::split_geometry(user).unwrap();
    let body_len = user + logical * 4 + max_log_blocks * (20 + pages * 4);
    let header_page = body_len.div_ceil(page_size);
    assert_eq!(fixture.close(), 0);
    layout.checkpoint_slots.iter().for_each(|&checkpoint_slot| {
        assert!(fixture.corrupt_byte(checkpoint_slot as u32, header_page as u32, 8));
    });
    assert_ne!(fixture.open(None), 0);
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn corrupt_journal_with_later_valid_records_fails_open() {
    let mut fixture = BlockFixture::new(4, 4);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    let total = fixture.ftl.dev().nr_segments();
    let layout = crate::ftl::block::journal::layout_for(
        total,
        fixture.ftl.pages_per_segment(),
        fixture.ftl.page_size(),
    )
    .unwrap();
    assert!(fixture.corrupt_byte(layout.journal_segment as u32, 0, 0));
    assert_ne!(fixture.open(None), 0);
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn crash_after_merge_begin_rolls_back_target_and_keeps_log_data() {
    let mut fixture = BlockFixture::new(8, 8);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.fail_meta_write_in(1);
    let err = fixture.trim().unwrap_err();
    assert_eq!(errno(&err), Some(libc::EIO));
    assert!(fixture
        .ftl
        .journal
        .as_ref()
        .is_some_and(|journal| journal.broken));
    assert!(fixture.ftl.segments.contains(&SegmentKind::Pending));

    assert_eq!(fixture.open(None), 0);
    assert!(fixture
        .ftl
        .segments
        .iter()
        .all(|&kind| kind != SegmentKind::Pending));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
    fixture.write_at(0, &page(0xB1)).unwrap();
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xB1));
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn checkpoint_compaction_alternates_slots_and_recovery_picks_newest() {
    let mut fixture = BlockFixture::new(8, 4);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    crate::ftl::block::journal::compact(&mut fixture.ftl).unwrap();
    let first = fixture.ftl.journal.as_ref().unwrap();
    assert_eq!(first.active_slot, Some(0));
    assert_eq!(first.generation, 1);

    fixture.write_at(0, &page(0xB1)).unwrap();
    crate::ftl::block::journal::compact(&mut fixture.ftl).unwrap();
    let second = fixture.ftl.journal.as_ref().unwrap();
    assert_eq!(second.active_slot, Some(1));
    assert_eq!(second.generation, 2);

    assert_eq!(fixture.open(None), 0);
    let recovered = fixture.ftl.journal.as_ref().unwrap();
    assert_eq!(recovered.active_slot, Some(1));
    assert_eq!(recovered.generation, 2);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xB1));
}

#[cfg(not(feature = "no-journal"))]
#[test]
fn recovery_quarantines_a_pending_segment_when_erase_fails() {
    let mut fixture = BlockFixture::new(8, 4);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.fail_meta_write_in(1);
    assert!(fixture.trim().is_err());
    let target = fixture
        .ftl
        .segments
        .iter()
        .position(|&kind| kind == SegmentKind::Pending)
        .expect("pending merge target") as u32;

    fixture.fail_erase_in(0);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(
        fixture.ftl.segments[target as usize],
        SegmentKind::Quarantined
    );
    assert!(bits::get_bit(&fixture.ftl.quarantine, target as u64));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
}
