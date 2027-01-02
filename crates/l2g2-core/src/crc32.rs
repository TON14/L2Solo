//! Pure-Rust, zero-dependency IEEE 802.3 CRC-32 (polynomial `0xEDB88320`),
//! accelerated with pure-safe slicing-by-8 lookup tables.

const POLY: u32 = 0xEDB8_8320;

const CRC32_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
};

/// Updates a running CRC-32 state with `bytes`.
#[inline]
pub fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let d0 = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let d1 = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc = CRC32_TABLES[7][(d0 & 0xFF) as usize]
            ^ CRC32_TABLES[6][((d0 >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((d0 >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][((d0 >> 24) & 0xFF) as usize]
            ^ CRC32_TABLES[3][(d1 & 0xFF) as usize]
            ^ CRC32_TABLES[2][((d1 >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((d1 >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((d1 >> 24) & 0xFF) as usize];
    }
    for &b in rem {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLES[0][idx];
    }
    !crc
}

/// Computes the IEEE 802.3 CRC-32 checksum of `bytes`.
#[inline]
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32_update(0, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ieee_known_vectors() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let full = crc32(b"The quick brown fox jumps over the lazy dog");
        assert_eq!(full, 0x414F_A339);
        let split = crc32_update(crc32(b"The quick brown "), b"fox jumps over the lazy dog");
        assert_eq!(split, full);
        let mut flipped = *b"The quick brown fox jumps over the lazy dog";
        flipped[10] ^= 0x01;
        assert_ne!(crc32(&flipped), full);
    }
}
