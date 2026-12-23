//! CRC32 checksum over a byte buffer, matching C's `include/crc32.h`.
//!
//! [`crc32`] is the one exported symbol in this module and keeps its C name
//! from before the migration. The safe callers this crate has pass slices that
//! stay alive for the call.

use std::os::raw::c_void;
use std::sync::OnceLock;

/// Compute the CRC32 checksum of `buf`.
///
/// # Safety
/// The caller must ensure that `buf` points to at least `size` valid bytes.
/// A null `buf` returns `initial ^ 0xFFFFFFFF`.
///
/// # Incremental Calculation
/// For incremental CRC32, XOR the previous result with `0xFFFFFFFF` and pass
/// it as the next `initial`. The function XORs its output with `0xFFFFFFFF`, so
/// chaining calls means reverting that final XOR on the way in.
#[no_mangle]
pub unsafe extern "C" fn crc32(buf: *const c_void, size: usize, initial: u32) -> u32 {
    if buf.is_null() || size == 0 {
        return initial ^ 0xFFFFFFFF;
    }

    let mut crc = initial;

    // SAFETY: the checks above guarantee that `buf` is not null and `size` is
    // positive. The caller must still ensure `buf` points to at least `size`
    // valid bytes.
    let slice = unsafe { std::slice::from_raw_parts(buf as *const u8, size) };

    let tables = crc32_tables();

    // Slice by 8: consume whole 8-byte chunks first.
    let (chunks, remainder) = slice.as_chunks::<8>();
    for chunk in chunks {
        let one = crc ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let two = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);

        crc = tables[7][(one & 0xFF) as usize]
            ^ tables[6][((one >> 8) & 0xFF) as usize]
            ^ tables[5][((one >> 16) & 0xFF) as usize]
            ^ tables[4][(one >> 24) as usize]
            ^ tables[3][(two & 0xFF) as usize]
            ^ tables[2][((two >> 8) & 0xFF) as usize]
            ^ tables[1][((two >> 16) & 0xFF) as usize]
            ^ tables[0][(two >> 24) as usize];
    }

    // The remainder is shorter than 8 bytes, so take it one byte at a time.
    for &byte in remainder {
        let index = ((crc ^ (byte as u32)) & 0xFF) as usize;
        crc = tables[0][index] ^ (crc >> 8);
    }

    crc ^ 0xFFFFFFFF
}

static CRC32_TAB: [u32; 256] = [
    0x00000000, 0x77073096, 0xee0e612c, 0x990951ba, 0x076dc419, 0x706af48f, 0xe963a535, 0x9e6495a3,
    0x0edb8832, 0x79dcb8a4, 0xe0d5e91e, 0x97d2d988, 0x09b64c2b, 0x7eb17cbd, 0xe7b82d07, 0x90bf1d91,
    0x1db71064, 0x6ab020f2, 0xf3b97148, 0x84be41de, 0x1adad47d, 0x6ddde4eb, 0xf4d4b551, 0x83d385c7,
    0x136c9856, 0x646ba8c0, 0xfd62f97a, 0x8a65c9ec, 0x14015c4f, 0x63066cd9, 0xfa0f3d63, 0x8d080df5,
    0x3b6e20c8, 0x4c69105e, 0xd56041e4, 0xa2677172, 0x3c03e4d1, 0x4b04d447, 0xd20d85fd, 0xa50ab56b,
    0x35b5a8fa, 0x42b2986c, 0xdbbbc9d6, 0xacbcf940, 0x32d86ce3, 0x45df5c75, 0xdcd60dcf, 0xabd13d59,
    0x26d930ac, 0x51de003a, 0xc8d75180, 0xbfd06116, 0x21b4f4b5, 0x56b3c423, 0xcfba9599, 0xb8bda50f,
    0x2802b89e, 0x5f058808, 0xc60cd9b2, 0xb10be924, 0x2f6f7c87, 0x58684c11, 0xc1611dab, 0xb6662d3d,
    0x76dc4190, 0x01db7106, 0x98d220bc, 0xefd5102a, 0x71b18589, 0x06b6b51f, 0x9fbfe4a5, 0xe8b8d433,
    0x7807c9a2, 0x0f00f934, 0x9609a88e, 0xe10e9818, 0x7f6a0dbb, 0x086d3d2d, 0x91646c97, 0xe6635c01,
    0x6b6b51f4, 0x1c6c6162, 0x856530d8, 0xf262004e, 0x6c0695ed, 0x1b01a57b, 0x8208f4c1, 0xf50fc457,
    0x65b0d9c6, 0x12b7e950, 0x8bbeb8ea, 0xfcb9887c, 0x62dd1ddf, 0x15da2d49, 0x8cd37cf3, 0xfbd44c65,
    0x4db26158, 0x3ab551ce, 0xa3bc0074, 0xd4bb30e2, 0x4adfa541, 0x3dd895d7, 0xa4d1c46d, 0xd3d6f4fb,
    0x4369e96a, 0x346ed9fc, 0xad678846, 0xda60b8d0, 0x44042d73, 0x33031de5, 0xaa0a4c5f, 0xdd0d7cc9,
    0x5005713c, 0x270241aa, 0xbe0b1010, 0xc90c2086, 0x5768b525, 0x206f85b3, 0xb966d409, 0xce61e49f,
    0x5edef90e, 0x29d9c998, 0xb0d09822, 0xc7d7a8b4, 0x59b33d17, 0x2eb40d81, 0xb7bd5c3b, 0xc0ba6cad,
    0xedb88320, 0x9abfb3b6, 0x03b6e20c, 0x74b1d29a, 0xead54739, 0x9dd277af, 0x04db2615, 0x73dc1683,
    0xe3630b12, 0x94643b84, 0x0d6d6a3e, 0x7a6a5aa8, 0xe40ecf0b, 0x9309ff9d, 0x0a00ae27, 0x7d079eb1,
    0xf00f9344, 0x8708a3d2, 0x1e01f268, 0x6906c2fe, 0xf762575d, 0x806567cb, 0x196c3671, 0x6e6b06e7,
    0xfed41b76, 0x89d32be0, 0x10da7a5a, 0x67dd4acc, 0xf9b9df6f, 0x8ebeeff9, 0x17b7be43, 0x60b08ed5,
    0xd6d6a3e8, 0xa1d1937e, 0x38d8c2c4, 0x4fdff252, 0xd1bb67f1, 0xa6bc5767, 0x3fb506dd, 0x48b2364b,
    0xd80d2bda, 0xaf0a1b4c, 0x36034af6, 0x41047a60, 0xdf60efc3, 0xa867df55, 0x316e8eef, 0x4669be79,
    0xcb61b38c, 0xbc66831a, 0x256fd2a0, 0x5268e236, 0xcc0c7795, 0xbb0b4703, 0x220216b9, 0x5505262f,
    0xc5ba3bbe, 0xb2bd0b28, 0x2bb45a92, 0x5cb36a04, 0xc2d7ffa7, 0xb5d0cf31, 0x2cd99e8b, 0x5bdeae1d,
    0x9b64c2b0, 0xec63f226, 0x756aa39c, 0x026d930a, 0x9c0906a9, 0xeb0e363f, 0x72076785, 0x05005713,
    0x95bf4a82, 0xe2b87a14, 0x7bb12bae, 0x0cb61b38, 0x92d28e9b, 0xe5d5be0d, 0x7cdcefb7, 0x0bdbdf21,
    0x86d3d2d4, 0xf1d4e242, 0x68ddb3f8, 0x1fda836e, 0x81be16cd, 0xf6b9265b, 0x6fb077e1, 0x18b74777,
    0x88085ae6, 0xff0f6a70, 0x66063bca, 0x11010b5c, 0x8f659eff, 0xf862ae69, 0x616bffd3, 0x166ccf45,
    0xa00ae278, 0xd70dd2ee, 0x4e048354, 0x3903b3c2, 0xa7672661, 0xd06016f7, 0x4969474d, 0x3e6e77db,
    0xaed16a4a, 0xd9d65adc, 0x40df0b66, 0x37d83bf0, 0xa9bcae53, 0xdebb9ec5, 0x47b2cf7f, 0x30b5ffe9,
    0xbdbdf21c, 0xcabac28a, 0x53b39330, 0x24b4a3a6, 0xbad03605, 0xcdd70693, 0x54de5729, 0x23d967bf,
    0xb3667a2e, 0xc4614ab8, 0x5d681b02, 0x2a6f2b94, 0xb40bbe37, 0xc30c8ea1, 0x5a05df1b, 0x2d02ef8d,
];

static CRC32_TABLES: OnceLock<[[u32; 256]; 8]> = OnceLock::new();

fn crc32_tables() -> &'static [[u32; 256]; 8] {
    CRC32_TABLES.get_or_init(|| {
        let mut tables = [[0u32; 256]; 8];
        tables[0] = CRC32_TAB;
        let mut previous = CRC32_TAB;
        for row in tables.iter_mut().skip(1) {
            for (slot, &prev) in row.iter_mut().zip(previous.iter()) {
                *slot = (prev >> 8) ^ CRC32_TAB[(prev & 0xFF) as usize];
            }
            previous = *row;
        }
        tables
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32_byte_by_byte(buf: &[u8], initial: u32) -> u32 {
        let mut crc = initial;
        for &byte in buf {
            let index = ((crc ^ (byte as u32)) & 0xFF) as usize;
            crc = CRC32_TAB[index] ^ (crc >> 8);
        }
        crc ^ 0xFFFFFFFF
    }

    #[test]
    fn test_slicing_by_8_matches_byte_by_byte() {
        let inputs = [
            b"".as_slice(),
            b"1".as_slice(),
            b"12".as_slice(),
            b"123".as_slice(),
            b"1234".as_slice(),
            b"12345".as_slice(),
            b"123456".as_slice(),
            b"1234567".as_slice(),
            b"12345678".as_slice(),
            b"123456789".as_slice(),
            b"12345678901234567890".as_slice(),
        ];

        for input in &inputs {
            let initial = 0xFFFFFFFF;
            let res_bytes = crc32_byte_by_byte(input, initial);
            // SAFETY: `input` is a live slice for the duration of the call.
            let res_slice = unsafe { crc32(input.as_ptr() as *const c_void, input.len(), initial) };
            assert_eq!(res_bytes, res_slice, "Failed for input: {input:?}");
        }
    }
}
