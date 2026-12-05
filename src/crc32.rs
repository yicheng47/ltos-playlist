const POLY: u32 = 0x04C1_1DB7;

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ POLY;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Non-reflected IEEE CRC-32 used by LTOS `HEAT` containers:
/// `poly = 0x04C11DB7`, `init = 0x00000000`, `refin = false`, `refout = false`, `xorout = 0x00000000`.
pub fn crc32_lotoo(bytes: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in bytes {
        let idx = ((crc >> 24) as u8 ^ b) as usize;
        crc = (crc << 8) ^ CRC_TABLE[idx];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::{POLY, crc32_lotoo};

    fn crc32_bitwise(bytes: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in bytes {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ POLY;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    #[test]
    fn known_vectors() {
        assert_eq!(crc32_lotoo(b""), 0x0000_0000);
        // Non-reflected IEEE CRC-32 with init=0, xorout=0 over ASCII "123456789".
        assert_eq!(crc32_lotoo(b"123456789"), 0x89A1_897F);
        assert_eq!(crc32_lotoo(&[0x00]), 0x0000_0000);
        assert_eq!(crc32_lotoo(&[0x01]), POLY);
        assert_eq!(crc32_lotoo(b"HEAT"), crc32_bitwise(b"HEAT"));
    }

    #[test]
    fn matches_bitwise_reference_across_patterns() {
        let samples: &[&[u8]] = &[
            b"",
            b"A",
            b"HEAT\x18\x02\x00\x00",
            b"ALL_PLAYLIST",
            &[0xFF; 64],
            &(0u8..=255u8).collect::<Vec<_>>(),
        ];
        for sample in samples {
            assert_eq!(crc32_lotoo(sample), crc32_bitwise(sample));
        }
    }
}
