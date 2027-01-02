//! Pure-Rust, zero-dependency IEEE 802.3 CRC-32 (polynomial `0xEDB88320`).

const POLY: u32 = 0xEDB8_8320;

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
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
        table[i] = crc;
        i += 1;
    }
    table
};

/// Updates a running CRC-32 state with `bytes`.
#[inline]
pub fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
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
