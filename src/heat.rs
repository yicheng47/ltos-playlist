use serde::Serialize;

use crate::crc32::crc32_lotoo;
use crate::error::{Error, Result};

pub const HEAT_MAGIC: &[u8; 4] = b"HEAT";
pub const HEAT_CONST: u32 = 0x0000_0218;
pub const HEAT_HEADER_LEN: usize = 0x220;
pub const HEAT_NAME_OFFSET: usize = 0x010;
pub const HEAT_NAME_BYTES: usize = 512;
pub const HEAT_MAX_NAME_UTF16_UNITS: usize = 255;

pub const RECORD_TYPE_LIST: u32 = 19;
pub const RECORD_TYPE_NEWLYLIST: u32 = 33;
pub const RECORD_TYPE_SORT: u32 = 144;

pub const SORT_PLAYLIST_ID: u32 = 19;
pub const SORT_PLAYLIST_NAME: &str = "ALL_PLAYLIST";

pub const SYSTEM_MAX_ID: u32 = 0x0010_0101;
pub const USER_MIN_ID: u32 = 0x0010_0102;

pub const ENTRY_TYPE_TRACK: u16 = 24;
pub const ENTRY_TYPE_PLAYLIST: u16 = 19;
pub const DEFAULT_GEN_FLAG: u16 = 0x31;

pub fn is_system_playlist(id: u32) -> bool {
    id <= SYSTEM_MAX_ID
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HeatEntry {
    pub id: u32,
    pub entry_type: u16,
    pub flag: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeatFile {
    pub playlist_id: u32,
    pub record_type: u32,
    pub name: String,
    pub entries: Vec<HeatEntry>,
    pub header_crc: u32,
    pub payload_crc: u32,
    pub header_crc_valid: bool,
    pub payload_crc_valid: bool,
    pub count_matches: bool,
}

impl HeatFile {
    pub fn new_playlist(playlist_id: u32, name: String, track_ids: &[u32], gen_flag: u16) -> Self {
        let entries = track_ids
            .iter()
            .map(|&id| HeatEntry {
                id,
                entry_type: ENTRY_TYPE_TRACK,
                flag: gen_flag,
            })
            .collect();
        Self {
            playlist_id,
            record_type: RECORD_TYPE_LIST,
            name,
            entries,
            header_crc: 0,
            payload_crc: 0,
            header_crc_valid: true,
            payload_crc_valid: true,
            count_matches: true,
        }
    }

    pub fn new_sort(playlist_ids: &[u32]) -> Self {
        let entries = playlist_ids
            .iter()
            .map(|&id| HeatEntry {
                id,
                entry_type: ENTRY_TYPE_PLAYLIST,
                flag: 0,
            })
            .collect();
        Self {
            playlist_id: SORT_PLAYLIST_ID,
            record_type: RECORD_TYPE_SORT,
            name: SORT_PLAYLIST_NAME.to_owned(),
            entries,
            header_crc: 0,
            payload_crc: 0,
            header_crc_valid: true,
            payload_crc_valid: true,
            count_matches: true,
        }
    }

    pub fn crc_valid(&self) -> bool {
        self.header_crc_valid && self.payload_crc_valid && self.count_matches
    }

    pub fn validate_as_sort(&self) -> Result<()> {
        if self.playlist_id != SORT_PLAYLIST_ID {
            return Err(Error::InvalidHeat(format!(
                "PlayListN_Sort has unexpected playlist_id {} (expected {SORT_PLAYLIST_ID})",
                self.playlist_id
            )));
        }
        if self.record_type != RECORD_TYPE_SORT {
            return Err(Error::InvalidHeat(format!(
                "PlayListN_Sort has unexpected record_type {} (expected {RECORD_TYPE_SORT})",
                self.record_type
            )));
        }
        if self.name != SORT_PLAYLIST_NAME {
            return Err(Error::InvalidHeat(format!(
                "PlayListN_Sort has unexpected name {:?} (expected {SORT_PLAYLIST_NAME:?})",
                self.name
            )));
        }
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.entry_type != ENTRY_TYPE_PLAYLIST || entry.flag != 0 {
                return Err(Error::InvalidHeat(format!(
                    "PlayListN_Sort entry #{idx} (id {}) has unexpected (type={}, flag={}); expected ({ENTRY_TYPE_PLAYLIST}, 0)",
                    entry.id, entry.entry_type, entry.flag
                )));
            }
        }
        Ok(())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEAT_HEADER_LEN {
            return Err(Error::InvalidHeat(format!(
                "file too short: {} bytes (minimum {HEAT_HEADER_LEN})",
                bytes.len()
            )));
        }
        if &bytes[0..4] != HEAT_MAGIC {
            return Err(Error::InvalidHeat(format!(
                "bad magic {:?} (expected {:?})",
                &bytes[0..4],
                HEAT_MAGIC
            )));
        }

        let header_const = read_u32_le(bytes, 0x004);
        if header_const != HEAT_CONST {
            return Err(Error::InvalidHeat(format!(
                "unexpected header constant 0x{header_const:08x} (expected 0x{HEAT_CONST:08x})"
            )));
        }

        let playlist_id = read_u32_le(bytes, 0x008);
        let record_type = read_u32_le(bytes, 0x00c);
        let name = decode_utf16le_nul(&bytes[HEAT_NAME_OFFSET..HEAT_NAME_OFFSET + HEAT_NAME_BYTES]);
        let header_count = read_u32_le(bytes, 0x210);
        let header_crc = read_u32_be(bytes, 0x214);
        let payload_crc = read_u32_be(bytes, 0x218);
        let payload_count = read_u32_le(bytes, 0x21c);

        let expected_len = (header_count as usize)
            .checked_mul(8)
            .and_then(|n| n.checked_add(HEAT_HEADER_LEN))
            .ok_or_else(|| Error::InvalidHeat(format!("entry count overflow: {header_count}")))?;
        if bytes.len() != expected_len {
            return Err(Error::InvalidHeat(format!(
                "length mismatch: file is {} bytes, header count {header_count} requires {expected_len}",
                bytes.len()
            )));
        }

        let computed_header_crc = crc32_lotoo(&bytes[0x000..0x214]);
        let computed_payload_crc = crc32_lotoo(&bytes[0x21c..]);

        let mut entries = Vec::with_capacity(header_count as usize);
        for i in 0..header_count as usize {
            let off = HEAT_HEADER_LEN + i * 8;
            entries.push(HeatEntry {
                id: read_u32_le(bytes, off),
                entry_type: read_u16_le(bytes, off + 4),
                flag: read_u16_le(bytes, off + 6),
            });
        }

        Ok(Self {
            playlist_id,
            record_type,
            name,
            entries,
            header_crc,
            payload_crc,
            header_crc_valid: header_crc == computed_header_crc,
            payload_crc_valid: payload_crc == computed_payload_crc,
            count_matches: header_count == payload_count,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        validate_playlist_name(&self.name)?;

        let count = u32::try_from(self.entries.len()).map_err(|_| {
            Error::InvalidHeat(format!(
                "too many entries ({}) for u32 count",
                self.entries.len()
            ))
        })?;
        let total_len = HEAT_HEADER_LEN
            .checked_add(
                self.entries
                    .len()
                    .checked_mul(8)
                    .ok_or_else(|| Error::InvalidHeat("entry buffer size overflow".to_owned()))?,
            )
            .ok_or_else(|| Error::InvalidHeat("file size overflow".to_owned()))?;

        let mut buf = vec![0u8; total_len];
        buf[0x000..0x004].copy_from_slice(HEAT_MAGIC);
        buf[0x004..0x008].copy_from_slice(&HEAT_CONST.to_le_bytes());
        buf[0x008..0x00c].copy_from_slice(&self.playlist_id.to_le_bytes());
        buf[0x00c..0x010].copy_from_slice(&self.record_type.to_le_bytes());

        for (i, unit) in self.name.encode_utf16().enumerate() {
            let off = HEAT_NAME_OFFSET + i * 2;
            buf[off..off + 2].copy_from_slice(&unit.to_le_bytes());
        }

        buf[0x210..0x214].copy_from_slice(&count.to_le_bytes());
        buf[0x21c..0x220].copy_from_slice(&count.to_le_bytes());

        for (i, entry) in self.entries.iter().enumerate() {
            let off = HEAT_HEADER_LEN + i * 8;
            buf[off..off + 4].copy_from_slice(&entry.id.to_le_bytes());
            buf[off + 4..off + 6].copy_from_slice(&entry.entry_type.to_le_bytes());
            buf[off + 6..off + 8].copy_from_slice(&entry.flag.to_le_bytes());
        }

        let header_crc = crc32_lotoo(&buf[0x000..0x214]);
        let payload_crc = crc32_lotoo(&buf[0x21c..]);
        buf[0x214..0x218].copy_from_slice(&header_crc.to_be_bytes());
        buf[0x218..0x21c].copy_from_slice(&payload_crc.to_be_bytes());

        Ok(buf)
    }
}

pub fn validate_playlist_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidName(
            "playlist name cannot be empty".to_owned(),
        ));
    }
    if name.contains('\0') {
        return Err(Error::InvalidName(
            "playlist name cannot contain NUL characters".to_owned(),
        ));
    }
    let units = name.encode_utf16().count();
    if units > HEAT_MAX_NAME_UTF16_UNITS {
        return Err(Error::InvalidName(format!(
            "playlist name is {units} UTF-16 code units (maximum {HEAT_MAX_NAME_UTF16_UNITS})"
        )));
    }
    Ok(())
}

fn decode_utf16le_nul(bytes: &[u8]) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .take_while(|&u| u != 0);
    char::decode_utf16(units)
        .map(|res| res.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn read_u32_be(bytes: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_playlist_and_unicode_name() {
        let heat = HeatFile::new_playlist(
            0x0010_011c,
            "测试歌单 Mix".to_owned(),
            &[1001, 1002, 1003],
            0x31,
        );
        let bytes = heat.encode().expect("encode");
        assert_eq!(bytes.len(), HEAT_HEADER_LEN + 3 * 8);
        assert_eq!(&bytes[0..4], b"HEAT");

        // Verify CRCs are stored big-endian at 0x214 and 0x218.
        let expected_h = crc32_lotoo(&bytes[0x000..0x214]);
        let expected_p = crc32_lotoo(&bytes[0x21c..]);
        assert_eq!(&bytes[0x214..0x218], &expected_h.to_be_bytes());
        assert_eq!(&bytes[0x218..0x21c], &expected_p.to_be_bytes());

        let parsed = HeatFile::parse(&bytes).expect("parse");
        assert!(parsed.crc_valid());
        assert!(parsed.header_crc_valid);
        assert!(parsed.payload_crc_valid);
        assert!(parsed.count_matches);
        assert_eq!(parsed.playlist_id, 0x0010_011c);
        assert_eq!(parsed.record_type, RECORD_TYPE_LIST);
        assert_eq!(parsed.name, "测试歌单 Mix");
        assert_eq!(parsed.entries.len(), 3);
        assert_eq!(
            parsed.entries[0],
            HeatEntry {
                id: 1001,
                entry_type: ENTRY_TYPE_TRACK,
                flag: 0x31
            }
        );
    }

    #[test]
    fn round_trip_empty_sort_file() {
        let sort = HeatFile::new_sort(&[]);
        let bytes = sort.encode().expect("encode empty sort");
        assert_eq!(bytes.len(), HEAT_HEADER_LEN);
        let parsed = HeatFile::parse(&bytes).expect("parse empty sort");
        assert!(parsed.crc_valid());
        assert_eq!(parsed.playlist_id, SORT_PLAYLIST_ID);
        assert_eq!(parsed.record_type, RECORD_TYPE_SORT);
        assert_eq!(parsed.name, SORT_PLAYLIST_NAME);
        assert!(parsed.entries.is_empty());
    }

    #[test]
    fn detects_header_and_payload_corruption() {
        let heat = HeatFile::new_playlist(USER_MIN_ID, "ROCK".to_owned(), &[100, 200], 0x31);
        let bytes = heat.encode().expect("encode");

        let mut bad_header = bytes.clone();
        bad_header[0x010] ^= 0x01;
        let parsed_h = HeatFile::parse(&bad_header).expect("parse bad header");
        assert!(!parsed_h.header_crc_valid);
        assert!(parsed_h.payload_crc_valid);
        assert!(!parsed_h.crc_valid());

        let mut bad_payload = bytes.clone();
        bad_payload[0x220] ^= 0x80;
        let parsed_p = HeatFile::parse(&bad_payload).expect("parse bad payload");
        assert!(parsed_p.header_crc_valid);
        assert!(!parsed_p.payload_crc_valid);
        assert!(!parsed_p.crc_valid());

        let mut bad_count = bytes.clone();
        bad_count[0x21c] ^= 0x01;
        let parsed_c = HeatFile::parse(&bad_count).expect("parse bad count");
        assert!(!parsed_c.count_matches);
        assert!(!parsed_c.payload_crc_valid);
        assert!(!parsed_c.crc_valid());
    }

    #[test]
    fn rejects_invalid_names_and_malformed_files() {
        let max_ok = "a".repeat(255);
        assert!(validate_playlist_name(&max_ok).is_ok());

        let too_long = "a".repeat(256);
        assert!(matches!(
            validate_playlist_name(&too_long),
            Err(Error::InvalidName(_))
        ));

        // 128 non-BMP characters = 256 UTF-16 code units -> must reject.
        let non_bmp_too_long = "🎵".repeat(128);
        assert_eq!(non_bmp_too_long.chars().count(), 128);
        assert_eq!(non_bmp_too_long.encode_utf16().count(), 256);
        assert!(matches!(
            validate_playlist_name(&non_bmp_too_long),
            Err(Error::InvalidName(_))
        ));

        assert!(matches!(
            validate_playlist_name(""),
            Err(Error::InvalidName(_))
        ));
        assert!(matches!(
            validate_playlist_name("a\0b"),
            Err(Error::InvalidName(_))
        ));

        assert!(matches!(
            HeatFile::parse(b"short"),
            Err(Error::InvalidHeat(_))
        ));

        let mut wrong_magic = HeatFile::new_sort(&[]).encode().unwrap();
        wrong_magic[0] = b'X';
        assert!(matches!(
            HeatFile::parse(&wrong_magic),
            Err(Error::InvalidHeat(_))
        ));
    }
}
