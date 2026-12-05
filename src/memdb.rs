use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 0x4000;

const KIND_FOLDER: u32 = 1;
const KIND_SONG: u32 = 4;
const KIND_ARTIST: u32 = 5;
const KIND_ALBUM: u32 = 6;
const KIND_GENRE: u32 = 7;
const KIND_ALBUM_ARTIST: u32 = 10;

// LTOS stores some ASCII/8-bit tag strings with bit 0x20 set in the record flags.
const FLAG_EIGHT_BIT_STRING: u32 = 0x20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Track {
    pub id: u32,
    pub path: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub genre: String,
    pub title: String,
    pub filename: String,
}

impl Track {
    pub fn matches_query(&self, query_lower: &str) -> bool {
        self.id.to_string().contains(query_lower)
            || self.path.to_lowercase().contains(query_lower)
            || self.artist.to_lowercase().contains(query_lower)
            || self.album_artist.to_lowercase().contains(query_lower)
            || self.album.to_lowercase().contains(query_lower)
            || self.genre.to_lowercase().contains(query_lower)
            || self.title.to_lowercase().contains(query_lower)
            || self.filename.to_lowercase().contains(query_lower)
    }
}

#[derive(Debug, Clone)]
struct FolderRecord {
    parent_id: u32,
    name: String,
}

#[derive(Debug, Clone, Default)]
pub struct MemDb {
    tracks: BTreeMap<u32, Track>,
}

impl MemDb {
    pub fn load(path: &Path) -> Result<Self> {
        let data = fs::read(path).map_err(|source| Error::io(path, source))?;
        Self::parse(&data)
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < PAGE_SIZE * 2 {
            return Err(Error::InvalidMemDb(format!(
                "file too small ({} bytes; expected at least {} bytes)",
                data.len(),
                PAGE_SIZE * 2
            )));
        }

        let mut folders: HashMap<u32, FolderRecord> = HashMap::new();
        let mut entity_recs: HashMap<(u32, u32), &[u8]> = HashMap::new();

        // Pass 1: 16-byte entity descriptors on 4-byte boundaries.
        let mut off = 0usize;
        while off + 16 <= data.len() {
            if data[off + 14] == 0x00 && data[off + 15] == 0x80 {
                let kind = read_u32_le(data, off);
                if matches!(
                    kind,
                    KIND_FOLDER
                        | KIND_SONG
                        | KIND_ARTIST
                        | KIND_ALBUM
                        | KIND_GENRE
                        | KIND_ALBUM_ARTIST
                ) {
                    let id = read_u32_le(data, off + 4);
                    let page = read_u16_le(data, off + 8);
                    let slot = read_u16_le(data, off + 10);
                    let len = read_u16_le(data, off + 12);
                    if let Some(rec) = read_slot(data, page, slot, len) {
                        if kind == KIND_FOLDER {
                            if let Some(folder) = parse_folder_record(rec) {
                                folders.entry(id).or_insert(folder);
                            }
                        } else if rec.len() >= 0x14 {
                            entity_recs.entry((kind, id)).or_insert(rec);
                        }
                    }
                }
            }
            off += 4;
        }

        // Pass 2: 20-byte master track descriptors on 4-byte boundaries.
        let mut tracks = BTreeMap::new();
        let mut off = 0usize;
        while off + 20 <= data.len() {
            if data[off + 10] == 0x00
                && data[off + 11] == 0x80
                && data[off + 16] == 0x38
                && data[off + 17] == 0x00
                && data[off + 18] == 0x00
                && data[off + 19] == 0x80
            {
                let tid = read_u32_le(data, off);
                let page_a = read_u16_le(data, off + 4);
                let slot_a = read_u16_le(data, off + 6);
                let len_a = read_u16_le(data, off + 8);
                if usize::from(len_a) >= 0x44
                    && let Some(rec) = read_slot(data, page_a, slot_a, len_a)
                    && let Some(track) = parse_track_record(tid, rec, &folders, &entity_recs)
                {
                    tracks.insert(tid, track);
                }
            }
            off += 4;
        }

        Ok(Self { tracks })
    }

    pub fn tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks.values()
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn get(&self, id: u32) -> Option<&Track> {
        self.tracks.get(&id)
    }

    pub fn search(&self, query: &str) -> Vec<&Track> {
        let query_lower = query.to_lowercase();
        self.tracks
            .values()
            .filter(|track| track.matches_query(&query_lower))
            .collect()
    }
}

fn read_slot(data: &[u8], page: u16, slot: u16, len: u16) -> Option<&[u8]> {
    if len == 0 || !slot.is_multiple_of(2) {
        return None;
    }
    let page_off = (usize::from(page) + 1).checked_mul(PAGE_SIZE)?;
    let slot_in_page = usize::from(slot / 2);
    if slot_in_page.checked_add(2)? > PAGE_SIZE {
        return None;
    }
    let slot_dir_off = page_off.checked_add(slot_in_page)?;
    let slot_dir_end = slot_dir_off.checked_add(2)?;
    if slot_dir_end > data.len() {
        return None;
    }
    let raw = u16::from_le_bytes([data[slot_dir_off], data[slot_dir_off + 1]]);
    if (raw & 0x8000) == 0 {
        return None;
    }
    let rec_in_page = usize::from(raw & 0x3fff);
    let len_usize = usize::from(len);
    if rec_in_page.checked_add(len_usize)? > PAGE_SIZE {
        return None;
    }
    let rec_off = page_off.checked_add(rec_in_page)?;
    let rec_end = rec_off.checked_add(len_usize)?;
    data.get(rec_off..rec_end)
}

fn parse_folder_record(rec: &[u8]) -> Option<FolderRecord> {
    if rec.len() < 0x40 {
        return None;
    }
    let parent_id = read_u32_le(rec, 0x00);
    let flags = read_u32_le(rec, 0x38);
    let name_bytes = read_u32_le(rec, 0x3c) as usize;
    let end = 0x40usize.checked_add(name_bytes)?;
    if end > rec.len() {
        return None;
    }
    let name = decode_memdb_string(&rec[0x40..end], (flags & FLAG_EIGHT_BIT_STRING) != 0);
    Some(FolderRecord { parent_id, name })
}

fn parse_track_record(
    tid: u32,
    rec: &[u8],
    folders: &HashMap<u32, FolderRecord>,
    entity_recs: &HashMap<(u32, u32), &[u8]>,
) -> Option<Track> {
    if rec.len() < 0x44 {
        return None;
    }
    let fname_bytes = usize::from(read_u16_le(rec, 0x3e));
    let title_bytes = usize::from(read_u16_le(rec, 0x40));
    let title_off = usize::from(read_u16_le(rec, 0x42));

    let expected_title_off = 0x44usize.checked_add(fname_bytes)?.checked_add(2)?;
    if expected_title_off != title_off {
        return None;
    }
    let title_end = title_off.checked_add(title_bytes)?;
    if title_end > rec.len() {
        return None;
    }

    let folder_id = read_u32_le(rec, 0x00);
    let song_id = read_u32_le(rec, 0x20);
    let artist_id = read_u32_le(rec, 0x24);
    let album_id = read_u32_le(rec, 0x28);
    let album_artist_id = read_u32_le(rec, 0x2c);
    let genre_id = read_u32_le(rec, 0x30);
    let flags = read_u32_le(rec, 0x34);

    let filename = decode_memdb_string(&rec[0x44..0x44 + fname_bytes], false);
    let inline_title = decode_memdb_string(
        &rec[title_off..title_end],
        (flags & FLAG_EIGHT_BIT_STRING) != 0,
    );
    let title = if inline_title.is_empty() {
        decode_entity_string(entity_recs, KIND_SONG, song_id)
    } else {
        inline_title
    };

    let artist = decode_entity_string(entity_recs, KIND_ARTIST, artist_id);
    let album = decode_entity_string(entity_recs, KIND_ALBUM, album_id);
    let album_artist = decode_entity_string(entity_recs, KIND_ALBUM_ARTIST, album_artist_id);
    let genre = decode_entity_string(entity_recs, KIND_GENRE, genre_id);

    let folder_path = reconstruct_folder_path(folder_id, folders);
    let path = if folder_path.is_empty() {
        filename.clone()
    } else {
        format!("{folder_path}/{filename}")
    };

    Some(Track {
        id: tid,
        path,
        artist,
        album_artist,
        album,
        genre,
        title,
        filename,
    })
}

fn decode_entity_string(entity_recs: &HashMap<(u32, u32), &[u8]>, kind: u32, id: u32) -> String {
    let Some(&rec) = entity_recs.get(&(kind, id)) else {
        return String::new();
    };
    if rec.len() < 0x14 {
        return String::new();
    }
    let flags = read_u32_le(rec, 0x0c);
    let str_bytes = read_u32_le(rec, 0x10) as usize;
    let Some(end) = 0x14usize.checked_add(str_bytes) else {
        return String::new();
    };
    if end > rec.len() {
        return String::new();
    }
    decode_memdb_string(&rec[0x14..end], (flags & FLAG_EIGHT_BIT_STRING) != 0)
}

fn reconstruct_folder_path(folder_id: u32, folders: &HashMap<u32, FolderRecord>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut cur = folder_id;

    while let Some(folder) = folders.get(&cur) {
        if !visited.insert(cur) {
            break;
        }
        // LTOS stores the SD mount root as a top-level folder like `/dev/rd0` with parent 0xFFFFFFFF.
        if folder.parent_id == u32::MAX && folder.name.starts_with("/dev/") {
            break;
        }
        let seg = folder.name.trim_matches('/');
        if !seg.is_empty() {
            parts.push(seg);
        }
        if folder.parent_id == u32::MAX || folder.parent_id == cur {
            break;
        }
        cur = folder.parent_id;
    }

    parts.reverse();
    parts.join("/")
}

fn decode_memdb_string(bytes: &[u8], is_eight_bit: bool) -> String {
    if is_eight_bit || !bytes.len().is_multiple_of(2) {
        let trimmed = match bytes.iter().position(|&b| b == 0) {
            Some(pos) => &bytes[..pos],
            None => bytes,
        };
        return match std::str::from_utf8(trimmed) {
            Ok(s) => s.to_owned(),
            Err(_) => trimmed.iter().map(|&b| char::from(b)).collect(),
        };
    }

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
