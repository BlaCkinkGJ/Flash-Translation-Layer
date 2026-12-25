//! End-to-end block FTL test over the module dispatch path.

use core::ptr;
use ftl_rust::device::{
    DeviceModule, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE,
};
use ftl_rust::flash::flash_device;
use ftl_rust::ftl::page::interface;
use ftl_rust::module::{self, BLOCK_FTL_MODULE};
use libc::off_t;

fn xorshift64(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

#[test]
fn block_ftl_sequential_and_random_match_reference_over_module_dispatch() {
    let mut flash: *mut flash_device = ptr::null_mut();
    assert_eq!(
        unsafe {
            module::ffi_module_init(BLOCK_FTL_MODULE, &mut flash, DeviceModule::Ramdisk as u64)
        },
        0
    );
    assert!(!flash.is_null());

    let open = unsafe { (*(*flash).f_op).open }.expect("the block FTL installs open");
    assert_eq!(
        unsafe { open(flash, ptr::null(), libc::O_CREAT | libc::O_RDWR) },
        0
    );

    let page_size = DEVICE_PAGE_SIZE;
    let pages_per_segment =
        1usize << (DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS + DEVICE_NR_PAGES_BITS) as usize;
    let window = pages_per_segment * page_size;
    let mut model: Vec<u8> = (0..window)
        .map(|index| ((index.wrapping_mul(31) + 7) % 251) as u8)
        .collect();
    let mut sequential = model.clone();
    assert_eq!(
        unsafe {
            interface::ffi_flash_write(flash, sequential.as_mut_ptr().cast(), sequential.len(), 0)
        },
        window as libc::ssize_t
    );

    // A full-page overwrite fills the first log block and forces one merge.
    let mut overwrite = vec![0x5au8; page_size];
    overwrite[0] = 0xa5;
    assert_eq!(
        unsafe {
            interface::ffi_flash_write(flash, overwrite.as_mut_ptr().cast(), overwrite.len(), 0)
        },
        page_size as libc::ssize_t
    );
    model[..page_size].copy_from_slice(&overwrite);

    // Random partial writes hit both page-aligned and mid-page boundaries.
    let chunk = page_size / 2;
    let offset_count = (window - chunk) / chunk + 1;
    let mut rng = 0x5f37_5678_9abc_def1u64;
    let mut random = vec![0u8; chunk];
    for _ in 0..300 {
        let index = (xorshift64(&mut rng) as usize) % offset_count;
        let offset = index * chunk;
        for byte in &mut random {
            *byte = (xorshift64(&mut rng) & 0xff) as u8;
        }
        assert_eq!(
            unsafe {
                interface::ffi_flash_write(
                    flash,
                    random.as_mut_ptr().cast(),
                    random.len(),
                    offset as off_t,
                )
            },
            chunk as libc::ssize_t
        );
        model[offset..offset + chunk].copy_from_slice(&random);
    }

    let mut readback = vec![0u8; window];
    assert_eq!(
        unsafe {
            interface::ffi_flash_read(flash, readback.as_mut_ptr().cast(), readback.len(), 0)
        },
        window as libc::ssize_t
    );
    assert_eq!(readback, model);

    let close = unsafe { (*(*flash).f_op).close }.expect("the block FTL installs close");
    assert_eq!(unsafe { close(flash) }, 0);
    assert_eq!(unsafe { module::ffi_module_exit(flash) }, 0);
}
