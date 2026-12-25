//! Behavioral tests for the block FTL.

use ::core::ptr;
use std::ffi::CString;

use crate::bits;
use crate::device::PADDR_EMPTY;
use crate::flash::{flash_device, flash_operations};
use crate::ftl::block::interface::BLOCK_FOPS;
use crate::ftl::block::test_support::{BlockFixture, TestConfig};
use crate::ftl::block::{SegmentKind, BLOCK_FTL_IOCTL_TRIM};
use crate::module::{self, BLOCK_FTL_MODULE};

const PAGE: usize = 64;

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
fn open_derives_the_space_split_and_closes_cleanly() {
    let mut fixture = BlockFixture::new(64, 2);
    assert_eq!(fixture.open(None), 0);
    assert_eq!(fixture.ftl.logical_blocks(), 55);
    assert_eq!(fixture.ftl.log_slots(), 8);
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
    for slot in &fixture.ftl.log_blocks {
        assert_eq!(slot.page_map.len(), 2);
        assert!(slot.page_map.iter().all(|entry| *entry == PADDR_EMPTY));
    }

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
    assert!(unsafe { (*too_small.dev).badseg_bitmap.is_null() });

    let mut with_bad = BlockFixture::with_config(TestConfig::new(4, 2).bad_segment(3));
    assert_eq!(with_bad.open(None), 0);
    assert_eq!(with_bad.ftl.logical_blocks(), 1);
    assert_eq!(with_bad.ftl.log_slots(), 1);
    assert_eq!(with_bad.ftl.capacity(), 2 * PAGE);
    assert_eq!(with_bad.ftl.segments[3], SegmentKind::Bad);
    assert_eq!(with_bad.ftl.free_segments.len(), 3);
    assert!(!with_bad.ftl.free_segments.contains(&3));
    assert_eq!(with_bad.close(), 0);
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
        fixture
            .write_at(capacity + 1, &one)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(
        fixture
            .write_at(capacity - 1, &[1u8; 2])
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(
        fixture
            .write_at(usize::MAX, &one)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(
        fixture
            .read_at(capacity, &mut one)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(
        fixture
            .read_at(capacity - 1, &mut [0u8; 2])
            .unwrap_err()
            .raw_os_error(),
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
    assert_eq!(fixture.ftl.log_slots(), 2);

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
        .all(|slot| slot.owner == PADDR_EMPTY && slot.pbn == PADDR_EMPTY));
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
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_ne!(fixture.ftl.block_map[1], PADDR_EMPTY);
    assert!(fixture
        .ftl
        .log_blocks
        .iter()
        .all(|slot| slot.owner == PADDR_EMPTY && slot.pbn == PADDR_EMPTY));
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
    let slot = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 1);
    assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 0);

    fixture.fail_write_in(0);
    let err = fixture.write_at(0, &page(0xB1)).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
    assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 0);
    assert_eq!(fixture.writes(), 1);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xA1));
}

#[test]
fn retry_after_failed_log_program_appends_to_the_next_page() {
    let mut fixture = BlockFixture::new(4, 3);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    let slot = fixture.ftl.log_of[0] as usize;
    fixture.fail_write_in(0);
    assert_eq!(
        fixture.write_at(0, &page(0xB1)).unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
    assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 0);
    fixture.write_at(0, &page(0xC1)).unwrap();
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 3);
    assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 2);
    assert_eq!(read_page(&mut fixture, 0, 0), page(0xC1));
}

#[test]
fn merge_program_failure_rolls_back_the_target_and_keeps_log_data() {
    let mut fixture = BlockFixture::new(4, 2);
    assert_eq!(fixture.open(None), 0);
    fixture.write_at(0, &page(0xA1)).unwrap();
    fixture.write_at(PAGE, &page(0xB1)).unwrap();
    let slot = fixture.ftl.log_of[0] as usize;
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);

    fixture.fail_write_in(0);
    let err = fixture.write_at(0, &page(0xC1)).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
    assert_eq!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(fixture.ftl.log_of[0] as usize, slot);
    assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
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
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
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
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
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
    assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
    assert_eq!(read_page(&mut fixture, 0, 0), page(0x56));
    assert_eq!(read_page(&mut fixture, 0, 1), page(0x78));
}

#[test]
fn flash_hooks_transfer_bytes_validate_requests_and_trim() {
    let mut fixture = BlockFixture::new(4, 2);
    let mut flash = flash_device {
        f_op: &BLOCK_FOPS,
        f_private: ptr::addr_of_mut!(*fixture.ftl) as *mut core::ffi::c_void,
        f_submodule_exit: None,
    };
    let open = BLOCK_FOPS.open.expect("block FTL installs open");
    let empty_name = CString::new("").unwrap();
    assert_eq!(
        unsafe {
            open(
                &mut flash,
                empty_name.as_ptr(),
                libc::O_CREAT | libc::O_RDWR,
            )
        },
        0
    );

    let write = BLOCK_FOPS.write.expect("block FTL installs write");
    let read = BLOCK_FOPS.read.expect("block FTL installs read");
    let ioctl = BLOCK_FOPS.ioctl.expect("block FTL installs ioctl");
    let close = BLOCK_FOPS.close.expect("block FTL installs close");

    let mut payload: Vec<u8> = (0..150u8).collect();
    assert_eq!(
        unsafe {
            write(
                &mut flash,
                payload.as_mut_ptr().cast(),
                payload.len(),
                10 as libc::off_t,
            )
        },
        payload.len() as libc::ssize_t
    );
    let mut buffer = vec![0u8; payload.len()];
    assert_eq!(
        unsafe {
            read(
                &mut flash,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                10 as libc::off_t,
            )
        },
        payload.len() as libc::ssize_t
    );
    assert_eq!(buffer, payload);

    assert_eq!(
        unsafe { write(&mut flash, payload.as_mut_ptr().cast(), 0, -1) },
        -(libc::EINVAL as libc::ssize_t)
    );
    assert_eq!(
        unsafe { read(&mut flash, buffer.as_mut_ptr().cast(), 1, -1) },
        -(libc::EINVAL as libc::ssize_t)
    );
    assert_eq!(unsafe { ioctl(&mut flash, BLOCK_FTL_IOCTL_TRIM as u32) }, 0);
    assert_eq!(
        unsafe { ioctl(&mut flash, (BLOCK_FTL_IOCTL_TRIM + 7) as u32) },
        -libc::EINVAL
    );
    assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
    assert_eq!(unsafe { close(&mut flash) }, 0);
}

#[test]
fn block_module_dispatch_installs_the_block_operations() {
    let mut flash: *mut flash_device = ptr::null_mut();
    assert_eq!(
        unsafe { module::ffi_module_init(BLOCK_FTL_MODULE, &mut flash, 0) },
        0
    );
    unsafe {
        assert_eq!((*flash).f_op, &BLOCK_FOPS as *const flash_operations);
        assert!(!(*flash).f_private.is_null());
        assert!((*flash).f_submodule_exit.is_some());
    }
    assert_eq!(unsafe { module::ffi_module_exit(flash) }, 0);

    let mut bad: *mut flash_device = ptr::null_mut();
    assert_eq!(
        unsafe { module::ffi_module_init(BLOCK_FTL_MODULE, &mut bad, u64::MAX) },
        -libc::EINVAL
    );
    assert!(bad.is_null());
}

#[test]
fn invalid_module_handle_and_unknown_names_are_rejected_or_ignored() {
    let mut flash = flash_device {
        f_op: ptr::null(),
        f_private: ptr::null_mut(),
        f_submodule_exit: None,
    };
    assert_eq!(
        unsafe { crate::ftl::block::interface::ffi_block_ftl_module_init(&mut flash, u64::MAX) },
        -libc::EINVAL
    );
    assert_eq!(flash.f_op, &BLOCK_FOPS as *const flash_operations);
    assert!(flash.f_private.is_null());
    assert!(flash.f_submodule_exit.is_none());
    assert_eq!(
        unsafe { crate::ftl::block::interface::ffi_block_ftl_module_exit(&mut flash) },
        0
    );
    assert_eq!(
        unsafe { crate::ftl::block::interface::ffi_block_ftl_module_exit(ptr::null_mut()) },
        0
    );

    let mut fixture = BlockFixture::new(4, 2);
    let mut flash = flash_device {
        f_op: &BLOCK_FOPS,
        f_private: ptr::addr_of_mut!(*fixture.ftl) as *mut core::ffi::c_void,
        f_submodule_exit: None,
    };
    let open = BLOCK_FOPS.open.expect("open");
    let name = CString::new("").unwrap();
    assert_eq!(
        unsafe { open(&mut flash, name.as_ptr(), libc::O_CREAT | libc::O_RDWR) },
        0
    );
    let read = BLOCK_FOPS.read.expect("read");
    let mut byte = [0u8; 1];
    assert_eq!(
        unsafe { read(ptr::null_mut(), byte.as_mut_ptr().cast(), 1, 0) },
        -(libc::EINVAL as libc::ssize_t)
    );
    assert_eq!(
        unsafe { read(&mut flash, ptr::null_mut(), 1, 0) },
        -(libc::EINVAL as libc::ssize_t)
    );
    assert_eq!(unsafe { BLOCK_FOPS.close.expect("close")(&mut flash) }, 0);
}
