use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser;
use ltos_playlist::cli::{Cli, Command, run, run_with_backup_root};
use ltos_playlist::error::Error;
use ltos_playlist::heat::{
    DEFAULT_GEN_FLAG, ENTRY_TYPE_PLAYLIST, ENTRY_TYPE_TRACK, HeatEntry, HeatFile, RECORD_TYPE_LIST,
    RECORD_TYPE_SORT, SORT_PLAYLIST_ID, SORT_PLAYLIST_NAME, SYSTEM_MAX_ID, USER_MIN_ID,
};
use ltos_playlist::m3u::resolve_m3u_file;
use ltos_playlist::memdb::{MemDb, PAGE_SIZE};
use ltos_playlist::store::{
    DeleteOptions, SetOptions, SortPlacement, SyncOptions, allocate_next_playlist_id,
    delete_playlist, detect_system_model_markers, list_file_path, list_playlists, memdb_path,
    resolve_gen_flag_for_mount, resolve_mount_with_scan_root, set_playlist, set_playlist_from_m3u,
    show_playlist, sort_path, sync_playlists, verify_mount,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ltos-playlist-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tempdir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Synthetic `MemDB` builder implementing LTOS's 16 KB slotted-page layout.
struct SyntheticMemDbBuilder {
    // Page 0 holds index descriptors; data pages start at page index 0 -> file offset (page + 1) * PAGE_SIZE.
    index_bytes: Vec<u8>,
    data_pages: Vec<Vec<u8>>,
    next_slot_index: Vec<usize>,
    next_record_end: Vec<usize>,
}

impl SyntheticMemDbBuilder {
    fn new() -> Self {
        let mut builder = Self {
            index_bytes: vec![0u8; PAGE_SIZE],
            data_pages: Vec::new(),
            next_slot_index: Vec::new(),
            next_record_end: Vec::new(),
        };
        builder.add_page();
        builder
    }

    fn add_page(&mut self) -> u16 {
        let idx = self.data_pages.len();
        self.data_pages.push(vec![0u8; PAGE_SIZE]);
        self.next_slot_index.push(0);
        self.next_record_end.push(PAGE_SIZE);
        idx as u16
    }

    fn insert_record(&mut self, record: &[u8]) -> (u16, u16, u16) {
        let len = record.len();
        assert!(len > 0 && len < PAGE_SIZE - 64);

        // Try current last page; allocate a new page if it does not fit.
        let mut page_idx = self.data_pages.len() - 1;
        let slot_dir_bytes = (self.next_slot_index[page_idx] + 1) * 2;
        if self.next_record_end[page_idx] < slot_dir_bytes + len + 16 {
            page_idx = usize::from(self.add_page());
        }

        let slot_idx = self.next_slot_index[page_idx];
        self.next_slot_index[page_idx] += 1;

        let rec_off = self.next_record_end[page_idx] - len;
        self.next_record_end[page_idx] = rec_off;

        let page = &mut self.data_pages[page_idx];
        page[rec_off..rec_off + len].copy_from_slice(record);
        // Slot value is `slot_dir_offset * 2`, so byte offset in page header is `slot / 2`.
        let slot_dir_off = slot_idx * 2;
        let raw_entry = 0x8000u16 | (rec_off as u16);
        page[slot_dir_off..slot_dir_off + 2].copy_from_slice(&raw_entry.to_le_bytes());

        (page_idx as u16, (slot_dir_off * 2) as u16, len as u16)
    }

    fn append_descriptor(&mut self, desc: &[u8]) {
        // Store descriptors in a dedicated vector packed at the beginning of page 0.
        if self.index_bytes.len() == PAGE_SIZE && self.index_bytes.iter().all(|&b| b == 0) {
            self.index_bytes.clear();
        }
        self.index_bytes.extend_from_slice(desc);
        assert!(self.index_bytes.len() <= PAGE_SIZE);
    }

    fn add_folder(&mut self, id: u32, parent_id: u32, name: &str) {
        let name_bytes = encode_utf16le(name);
        let mut rec = vec![0u8; 0x40 + name_bytes.len() + 2];
        rec[0x00..0x04].copy_from_slice(&parent_id.to_le_bytes());
        rec[0x3c..0x40].copy_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        rec[0x40..0x40 + name_bytes.len()].copy_from_slice(&name_bytes);
        let (page, slot, len) = self.insert_record(&rec);

        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[4..8].copy_from_slice(&id.to_le_bytes());
        desc[8..10].copy_from_slice(&page.to_le_bytes());
        desc[10..12].copy_from_slice(&slot.to_le_bytes());
        desc[12..14].copy_from_slice(&len.to_le_bytes());
        desc[14] = 0x00;
        desc[15] = 0x80;
        self.append_descriptor(&desc);
    }

    fn add_entity_str(&mut self, kind: u32, id: u32, value: &str, eight_bit: bool) {
        let raw = if eight_bit {
            value.as_bytes().to_vec()
        } else {
            encode_utf16le(value)
        };
        let mut rec = vec![0u8; 0x14 + raw.len() + 2];
        let flags: u32 = if eight_bit { 0x21 } else { 0x09 };
        rec[0x0c..0x10].copy_from_slice(&flags.to_le_bytes());
        rec[0x10..0x14].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        rec[0x14..0x14 + raw.len()].copy_from_slice(&raw);
        let (page, slot, len) = self.insert_record(&rec);

        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&kind.to_le_bytes());
        desc[4..8].copy_from_slice(&id.to_le_bytes());
        desc[8..10].copy_from_slice(&page.to_le_bytes());
        desc[10..12].copy_from_slice(&slot.to_le_bytes());
        desc[12..14].copy_from_slice(&len.to_le_bytes());
        desc[14] = 0x00;
        desc[15] = 0x80;
        self.append_descriptor(&desc);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_track(
        &mut self,
        tid: u32,
        folder_id: u32,
        song_id: u32,
        artist_id: u32,
        album_id: u32,
        album_artist_id: u32,
        genre_id: u32,
        filename: &str,
        title: &str,
        eight_bit_title: bool,
    ) {
        let fname_raw = encode_utf16le(filename);
        let title_raw = if eight_bit_title {
            title.as_bytes().to_vec()
        } else {
            encode_utf16le(title)
        };
        let title_off = 0x44 + fname_raw.len() + 2;
        let mut rec = vec![0u8; title_off + title_raw.len() + 2];
        rec[0x00..0x04].copy_from_slice(&folder_id.to_le_bytes());
        rec[0x20..0x24].copy_from_slice(&song_id.to_le_bytes());
        rec[0x24..0x28].copy_from_slice(&artist_id.to_le_bytes());
        rec[0x28..0x2c].copy_from_slice(&album_id.to_le_bytes());
        rec[0x2c..0x30].copy_from_slice(&album_artist_id.to_le_bytes());
        rec[0x30..0x34].copy_from_slice(&genre_id.to_le_bytes());
        let flags: u32 = if eight_bit_title { 0x21 } else { 0x09 };
        rec[0x34..0x38].copy_from_slice(&flags.to_le_bytes());
        rec[0x3e..0x40].copy_from_slice(&(fname_raw.len() as u16).to_le_bytes());
        rec[0x40..0x42].copy_from_slice(&(title_raw.len() as u16).to_le_bytes());
        rec[0x42..0x44].copy_from_slice(&(title_off as u16).to_le_bytes());
        rec[0x44..0x44 + fname_raw.len()].copy_from_slice(&fname_raw);
        rec[title_off..title_off + title_raw.len()].copy_from_slice(&title_raw);

        let (page_a, slot_a, len_a) = self.insert_record(&rec);

        let mut desc = [0u8; 20];
        desc[0..4].copy_from_slice(&tid.to_le_bytes());
        desc[4..6].copy_from_slice(&page_a.to_le_bytes());
        desc[6..8].copy_from_slice(&slot_a.to_le_bytes());
        desc[8..10].copy_from_slice(&len_a.to_le_bytes());
        desc[10] = 0x00;
        desc[11] = 0x80;
        // pageB/slotB placeholder + signature bytes.
        desc[16] = 0x38;
        desc[17] = 0x00;
        desc[18] = 0x00;
        desc[19] = 0x80;
        self.append_descriptor(&desc);
    }

    fn build(mut self) -> Vec<u8> {
        self.index_bytes.resize(PAGE_SIZE, 0);
        let mut out = Vec::with_capacity((1 + self.data_pages.len()) * PAGE_SIZE);
        out.extend_from_slice(&self.index_bytes);
        for page in self.data_pages {
            out.extend_from_slice(&page);
        }
        out
    }
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn populate_synthetic_mount(root: &Path) {
    fs::create_dir_all(root.join("MEDIA_SYSTEM")).unwrap();
    fs::create_dir_all(root.join("Playlist").join("Newlylist")).unwrap();

    let mut b = SyntheticMemDbBuilder::new();
    // Root `/dev/rd0` -> music -> Electronic / Jazz / 测试
    b.add_folder(65536, u32::MAX, "/dev/rd0");
    b.add_folder(65538, 65536, "music");
    b.add_folder(65540, 65538, "Electronic");
    b.add_folder(65541, 65540, "Album One");
    b.add_folder(65542, 65538, "Jazz");
    b.add_folder(65543, 65542, "Sample Quartet");
    b.add_folder(65544, 65538, "测试");

    b.add_entity_str(4, 1, "Morning Light", false);
    b.add_entity_str(5, 1, "Example Artist", false);
    b.add_entity_str(6, 1, "Album One", false);
    b.add_entity_str(10, 1, "Example Artist", false);
    b.add_entity_str(7, 1, "Electronic", false);

    // Exercise 8-bit encoding flag (`0x20`) as used by LTOS MemDB for some ASCII tags.
    b.add_entity_str(4, 2, "Blue Room", true);
    b.add_entity_str(5, 2, "Sample Quartet", true);
    b.add_entity_str(6, 2, "Late Session", true);
    b.add_entity_str(10, 2, "Sample Quartet", false);
    b.add_entity_str(7, 2, "Jazz", true);

    b.add_entity_str(4, 3, "星光", false);
    b.add_entity_str(5, 3, "测试歌手", false);
    b.add_entity_str(6, 3, "测试专辑", false);
    b.add_entity_str(10, 3, "测试歌手", false);
    b.add_entity_str(7, 3, "Pop", false);

    b.add_track(
        1001,
        65541,
        1,
        1,
        1,
        1,
        1,
        "01. Morning Light.flac",
        "Morning Light",
        false,
    );
    b.add_track(
        1002,
        65543,
        2,
        2,
        2,
        2,
        2,
        "01. Blue Room.flac",
        "Blue Room",
        true,
    );
    // Empty inline title tests fallback to kind=4 song entity.
    b.add_track(1003, 65544, 3, 3, 3, 3, 3, "02. Starlight.flac", "", false);

    fs::write(root.join("MEDIA_SYSTEM").join("MemDB"), b.build()).unwrap();

    // System_Data with gen_flag = 0x41 at 0x4e.
    let mut sys_data = vec![0u8; 0x80];
    sys_data[0x4e..0x50].copy_from_slice(&0x0041u16.to_le_bytes());
    fs::write(root.join("MEDIA_SYSTEM").join("System_Data"), sys_data).unwrap();

    // Write system playlists + one existing user playlist + PlayListN_Sort + Newlylist file.
    let fav = HeatFile::new_playlist(1_048_577, "LISTN_1048577".to_owned(), &[1001], 0x11);
    let playing = HeatFile::new_playlist(1_048_579, "PLAYING".to_owned(), &[1002], 0x41);
    let mix_a = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[1001, 1002], 0x21);
    let sort = HeatFile::new_sort(&[USER_MIN_ID, 1_048_577]);

    fs::write(list_file_path(root, 1_048_577), fav.encode().unwrap()).unwrap();
    fs::write(list_file_path(root, 1_048_579), playing.encode().unwrap()).unwrap();
    fs::write(list_file_path(root, USER_MIN_ID), mix_a.encode().unwrap()).unwrap();
    fs::write(sort_path(root), sort.encode().unwrap()).unwrap();

    // Newlylist file occupying 1048857 so next allocated ID starts at 1048858.
    let newly = HeatFile {
        playlist_id: 1_048_857,
        record_type: 33,
        name: "NEWLYL_1048857".to_owned(),
        entries: vec![],
        header_crc: 0,
        payload_crc: 0,
        header_crc_valid: true,
        payload_crc_valid: true,
        count_matches: true,
    };
    fs::write(
        root.join("Playlist")
            .join("Newlylist")
            .join("NEWLYL_1048857"),
        newly.encode().unwrap(),
    )
    .unwrap();
}

fn setup_synthetic_mount(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    populate_synthetic_mount(dir.path());
    dir
}

#[test]
fn memdb_parses_slotted_pages_eight_bit_strings_and_folder_cycles() {
    let mut b = SyntheticMemDbBuilder::new();
    // Create a 2-node folder cycle: 10 -> 11 -> 10.
    b.add_folder(10, 11, "LoopA");
    b.add_folder(11, 10, "LoopB");
    // Self-cycle folder: 12 -> 12.
    b.add_folder(12, 12, "SelfLoop");
    b.add_entity_str(5, 1, "Test Trio", true);
    b.add_entity_str(6, 1, "Session A", false);
    b.add_track(
        1001,
        10,
        0,
        1,
        1,
        0,
        0,
        "01. Track One.flac",
        "Track One",
        true,
    );
    b.add_track(
        1002,
        12,
        0,
        1,
        1,
        0,
        0,
        "02. Track Two.flac",
        "Track Two",
        false,
    );

    let db = MemDb::parse(&b.build()).expect("parse cyclic MemDB");
    assert_eq!(db.len(), 2);

    let t1 = db.get(1001).unwrap();
    assert_eq!(t1.path, "LoopB/LoopA/01. Track One.flac");
    assert_eq!(t1.artist, "Test Trio");
    assert_eq!(t1.title, "Track One");

    let t2 = db.get(1002).unwrap();
    assert_eq!(t2.path, "SelfLoop/02. Track Two.flac");

    // Case-insensitive search across fields including id.
    assert_eq!(db.search("TRIO").len(), 2);
    assert_eq!(db.search("track one").len(), 1);
    assert_eq!(db.search("1002").len(), 1);
    assert_eq!(db.search("loopb").len(), 1);
}

#[test]
fn memdb_ignores_out_of_bounds_descriptors_safely() {
    let mut blob = vec![0u8; PAGE_SIZE * 2];
    // Bogus entity descriptor pointing past EOF.
    blob[0..4].copy_from_slice(&5u32.to_le_bytes());
    blob[4..8].copy_from_slice(&99u32.to_le_bytes());
    blob[8..10].copy_from_slice(&99u16.to_le_bytes()); // page 99 out of bounds
    blob[10..12].copy_from_slice(&0u16.to_le_bytes());
    blob[12..14].copy_from_slice(&32u16.to_le_bytes());
    blob[14] = 0x00;
    blob[15] = 0x80;

    // Bogus track descriptor with odd slot.
    blob[20..24].copy_from_slice(&777u32.to_le_bytes());
    blob[24..26].copy_from_slice(&0u16.to_le_bytes());
    blob[26..28].copy_from_slice(&3u16.to_le_bytes()); // odd slot
    blob[28..30].copy_from_slice(&0x50u16.to_le_bytes());
    blob[30] = 0x00;
    blob[31] = 0x80;
    blob[36] = 0x38;
    blob[39] = 0x80;

    let db = MemDb::parse(&blob).expect("parse safe");
    assert!(db.is_empty());
}

#[test]
fn id_allocation_avoids_newlylist_and_system_ids() {
    let mount = setup_synthetic_mount("id-alloc");
    // Existing: system 1048577/1048579, user 1048834, Newlylist 1048857 -> next must be 1048858.
    assert_eq!(allocate_next_playlist_id(mount.path()).unwrap(), 1_048_858);

    // AppleDouble sidecars must be ignored.
    fs::write(
        mount.path().join("Playlist").join("._LISTN_9999999"),
        b"junk",
    )
    .unwrap();
    assert_eq!(allocate_next_playlist_id(mount.path()).unwrap(), 1_048_858);

    // Fresh empty Playlist dir starts at USER_MIN_ID (0x100102 = 1048834).
    let empty = TempDir::new("id-alloc-empty");
    fs::create_dir_all(empty.path().join("Playlist")).unwrap();
    assert_eq!(
        allocate_next_playlist_id(empty.path()).unwrap(),
        USER_MIN_ID
    );
}

#[test]
fn gen_flag_precedence() {
    let mount = setup_synthetic_mount("gen-flag");
    // 1. Only single byte System_Data[0x4e] supplies generation; pin nonzero neighbor at 0x4f.
    let mut sys_with_neighbor = vec![0u8; 0x80];
    sys_with_neighbor[0x4e] = 0x41;
    sys_with_neighbor[0x4f] = 0x99;
    fs::write(
        mount.path().join("MEDIA_SYSTEM").join("System_Data"),
        sys_with_neighbor,
    )
    .unwrap();
    assert_eq!(resolve_gen_flag_for_mount(mount.path()).unwrap(), 0x41);

    // 2. When System_Data[0x4e] is 0x00 and neighbor 0x4f is nonzero (0x01), must fall back to max
    //    existing user LISTN_* flag (MIX_A has 0x21; PLAYING's 0x41 is system and ignored), NOT 0x0100.
    let mut zero_4e_nonzero_4f = vec![0u8; 0x80];
    zero_4e_nonzero_4f[0x4e] = 0x00;
    zero_4e_nonzero_4f[0x4f] = 0x01;
    fs::write(
        mount.path().join("MEDIA_SYSTEM").join("System_Data"),
        zero_4e_nonzero_4f,
    )
    .unwrap();
    assert_eq!(resolve_gen_flag_for_mount(mount.path()).unwrap(), 0x21);

    // 3. When no System_Data and no user playlists exist, fall back to DEFAULT_GEN_FLAG (0x31).
    fs::remove_file(mount.path().join("MEDIA_SYSTEM").join("System_Data")).unwrap();
    fs::remove_file(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    assert_eq!(
        resolve_gen_flag_for_mount(mount.path()).unwrap(),
        DEFAULT_GEN_FLAG
    );
}

#[test]
fn m3u_resolution_normalizes_paths_and_reports_all_unmatched_lines() {
    let mount = setup_synthetic_mount("m3u");
    let db = MemDb::load(&mount.path().join("MEDIA_SYSTEM").join("MemDB")).unwrap();

    let m3u_ok = mount.path().join("good.m3u8");
    let mount_prefix = mount.path().display();
    let content = format!(
        "\u{feff}#EXTM3U\n\
         #EXTINF:240,Morning Light\n\
         \n\
         {mount_prefix}/music/Electronic/Album One/01. Morning Light.flac\n\
         \\MUSIC\\Jazz\\Sample Quartet\\01. Blue Room.flac\n\
         ./music/测试/02. Starlight.flac\n\
         /dev/rd0/music/Electronic/Album One/01. Morning Light.flac\n"
    );
    fs::write(&m3u_ok, content).unwrap();

    let ids = resolve_m3u_file(&m3u_ok, mount.path(), &db).expect("resolve m3u");
    assert_eq!(ids, vec![1001, 1002, 1003, 1001]);

    // Unmatched lines must all be reported together.
    let m3u_bad = mount.path().join("bad.m3u");
    fs::write(
        &m3u_bad,
        "#EXTM3U\nmusic/Electronic/Album One/01. Morning Light.flac\nmusic/missing_one.flac\n# comment\nmusic/missing_two.flac\n",
    )
    .unwrap();
    let err = resolve_m3u_file(&m3u_bad, mount.path(), &db).unwrap_err();
    match err {
        Error::UnmatchedM3uPaths { unmatched, .. } => {
            assert_eq!(
                unmatched,
                vec![
                    (3, "music/missing_one.flac".to_owned()),
                    (5, "music/missing_two.flac".to_owned()),
                ]
            );
        }
        other => panic!("expected UnmatchedM3uPaths, got {other:?}"),
    }

    // Empty / comment-only M3U must fail.
    let m3u_empty = mount.path().join("empty.m3u");
    fs::write(&m3u_empty, "#EXTM3U\n\n# nothing here\n").unwrap();
    assert!(matches!(
        resolve_m3u_file(&m3u_empty, mount.path(), &db),
        Err(Error::EmptyM3u(_))
    ));
}

#[test]
fn set_update_dry_run_backup_and_delete_workflow() {
    let mount = setup_synthetic_mount("workflow");
    let backups = TempDir::new("workflow-backups");

    // 1. List initial state: PlayListN_Sort order + PLAYING orphan.
    let report = list_playlists(mount.path()).unwrap();
    assert!(report.sort_file.crc_valid);
    assert_eq!(report.playlists.len(), 3);
    assert_eq!(report.playlists[0].name, "MIX_A");
    assert!(!report.playlists[0].orphan);
    assert_eq!(report.playlists[1].id, 1_048_577);
    assert!(report.playlists[1].is_system);
    assert_eq!(report.playlists[2].name, "PLAYING");
    assert!(report.playlists[2].orphan);

    // 2. Dry-run create writes nothing and creates no backup.
    let dry = set_playlist(
        mount.path(),
        "Evening Mix",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: true,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(dry.created);
    assert!(dry.dry_run);
    assert_eq!(dry.playlist_id, 1_048_858);
    assert!(dry.backup_dir.is_none());
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);

    // 3. Real create (defaults to top) backs up and writes valid HEAT + PlayListN_Sort.
    let created = set_playlist(
        mount.path(),
        "Evening Mix",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(created.created);
    assert_eq!(created.playlist_id, 1_048_858);
    assert_eq!(created.gen_flag, 0x41);
    assert_eq!(created.sort_index, 0);
    let backup_path = created.backup_dir.expect("backup created");
    assert!(backup_path.join("Playlist").join("PlayListN_Sort").exists());
    assert!(
        backup_path
            .join("Playlist")
            .join("Newlylist")
            .join("NEWLYL_1048857")
            .exists()
    );

    let written_pl =
        HeatFile::parse(&fs::read(list_file_path(mount.path(), 1_048_858)).unwrap()).unwrap();
    assert!(written_pl.crc_valid());
    assert_eq!(written_pl.record_type, RECORD_TYPE_LIST);
    assert_eq!(written_pl.entries.len(), 2);
    assert_eq!(written_pl.entries[0].entry_type, ENTRY_TYPE_TRACK);
    assert_eq!(written_pl.entries[0].flag, 0x41);

    let written_sort = HeatFile::parse(&fs::read(sort_path(mount.path())).unwrap()).unwrap();
    assert!(written_sort.crc_valid());
    assert_eq!(
        written_sort
            .entries
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>(),
        vec![1_048_858, USER_MIN_ID, 1_048_577]
    );
    assert!(
        written_sort
            .entries
            .iter()
            .all(|e| e.entry_type == ENTRY_TYPE_PLAYLIST && e.flag == 0)
    );

    // 4. Updating existing playlist keeps its sort position (MIX_A is at index 1).
    let updated = set_playlist(
        mount.path(),
        "MIX_A",
        &[1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(!updated.created);
    assert_eq!(updated.playlist_id, USER_MIN_ID);
    assert_eq!(updated.sort_index, 1);
    assert!(updated.backup_dir.is_none());

    // 5. Updating with --bottom moves MIX_A to the end.
    let moved = set_playlist(
        mount.path(),
        "MIX_A",
        &[1003, 1002],
        &mut SetOptions {
            placement: SortPlacement::Bottom,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert_eq!(moved.sort_index, 2);
    let sort_after_move = HeatFile::parse(&fs::read(sort_path(mount.path())).unwrap()).unwrap();
    assert_eq!(
        sort_after_move
            .entries
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>(),
        vec![1_048_858, 1_048_577, USER_MIN_ID]
    );

    // 6. Missing track ID fails cleanly without changing disk.
    let err = set_playlist(
        mount.path(),
        "Bad Tracks",
        &[1001, 999_999],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::MissingTracks(ids) if ids == vec![999_999]));
    assert!(!list_file_path(mount.path(), 1_048_859).exists());

    // 7. Show resolves by name and ID.
    let detail = show_playlist(mount.path(), "Evening Mix").unwrap();
    assert_eq!(detail.id, 1_048_858);
    assert_eq!(detail.tracks.len(), 2);
    assert_eq!(detail.tracks[1].track.as_ref().unwrap().title, "星光");

    // 8. Delete dry-run does not delete file.
    let del_dry = delete_playlist(
        mount.path(),
        "Evening Mix",
        &mut DeleteOptions {
            dry_run: true,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(del_dry.dry_run);
    assert!(del_dry.removed_from_sort);
    assert!(list_file_path(mount.path(), 1_048_858).exists());

    // 9. Real delete removes file, updates & re-signs PlayListN_Sort, and saves backup.
    let deleted = delete_playlist(
        mount.path(),
        "1048858",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(!deleted.dry_run);
    assert!(deleted.removed_from_sort);
    assert!(deleted.backup_dir.is_some());
    assert!(!list_file_path(mount.path(), 1_048_858).exists());

    let sort_after_del = HeatFile::parse(&fs::read(sort_path(mount.path())).unwrap()).unwrap();
    assert!(sort_after_del.crc_valid());
    assert_eq!(
        sort_after_del
            .entries
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>(),
        vec![1_048_577, USER_MIN_ID]
    );
}

#[test]
fn system_playlists_are_strictly_protected() {
    let mount = setup_synthetic_mount("sys-protect");

    for force in [false, true] {
        for sys_name in ["PLAYING", "playing", "LISTN_1048577", "listn_1048577"] {
            let err = set_playlist(
                mount.path(),
                sys_name,
                &[1001],
                &mut SetOptions {
                    placement: SortPlacement::Top,
                    dry_run: false,
                    no_backup: true,
                    force,
                    backup_root: None,
                    on_backup: None,
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::SystemPlaylistRefused { .. }),
                "expected refusal for set {sys_name} (force={force}), got {err:?}"
            );
        }

        for target in [
            "1048577",
            "id:1048577",
            "PLAYING",
            "LISTN_1048577",
            &SYSTEM_MAX_ID.to_string(),
            &format!("id:{SYSTEM_MAX_ID}"),
        ] {
            let err = delete_playlist(
                mount.path(),
                target,
                &mut DeleteOptions {
                    dry_run: false,
                    no_backup: true,
                    force,
                    backup_root: None,
                    on_backup: None,
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::SystemPlaylistRefused { .. }),
                "expected refusal for delete {target} (force={force}), got {err:?}"
            );
        }
    }
    assert!(list_file_path(mount.path(), 1_048_577).exists());
    assert!(list_file_path(mount.path(), 1_048_579).exists());
}

#[test]
fn list_reports_corrupted_crc_without_failing() {
    let mount = setup_synthetic_mount("corrupt-list");
    let mix_path = list_file_path(mount.path(), USER_MIN_ID);
    let mut bytes = fs::read(&mix_path).unwrap();
    bytes[0x220] ^= 0xFF; // corrupt payload
    fs::write(&mix_path, bytes).unwrap();

    let report = list_playlists(mount.path()).unwrap();
    let mix = report
        .playlists
        .iter()
        .find(|p| p.id == USER_MIN_ID)
        .unwrap();
    assert!(!mix.crc_valid);
    assert!(mix.header_crc_valid);
    assert!(!mix.payload_crc_valid);
}

#[test]
fn cli_parsing_and_execution() {
    let mount = setup_synthetic_mount("cli");

    // Global --mount works after subcommand too; --ids supports comma-separated and repeatable flags.
    let cli = Cli::try_parse_from([
        "ltos-playlist",
        "set",
        "Mix",
        "--ids",
        "1001,1002",
        "--ids",
        "1003",
        "--bottom",
        "--dry-run",
        "--mount",
        mount.path().to_str().unwrap(),
    ])
    .expect("parse set cli");

    match &cli.command {
        Command::Set(args) => {
            assert_eq!(args.ids.as_deref(), Some(&[1001, 1002, 1003][..]));
            assert!(args.bottom);
            assert!(args.dry_run);
        }
        _ => panic!("expected Set"),
    }

    let mut out = Vec::new();
    run(cli, &mut out).expect("run dry-run set");
    let stdout = String::from_utf8(out).unwrap();
    assert!(stdout.contains("[dry-run] Would create playlist \"Mix\""));

    // Mutually exclusive --ids and --from-m3u must be rejected.
    assert!(
        Cli::try_parse_from([
            "ltos-playlist",
            "set",
            "Bad",
            "--ids",
            "1",
            "--from-m3u",
            "a.m3u"
        ])
        .is_err()
    );

    // Missing both --ids and --from-m3u must be rejected.
    assert!(Cli::try_parse_from(["ltos-playlist", "set", "Bad"]).is_err());

    // Mutually exclusive --top and --bottom must be rejected.
    assert!(
        Cli::try_parse_from([
            "ltos-playlist",
            "set",
            "Bad",
            "--ids",
            "1",
            "--top",
            "--bottom"
        ])
        .is_err()
    );

    // Run `tracks --json` and verify valid JSON output.
    let mut tracks_out = Vec::new();
    let cli_tracks = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "tracks",
        "--search",
        "quartet",
        "--json",
    ])
    .unwrap();
    run(cli_tracks, &mut tracks_out).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&tracks_out).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert_eq!(parsed[0]["id"], 1002);
    assert_eq!(parsed[0]["artist"], "Sample Quartet");
    assert_eq!(parsed[0]["album"], "Late Session");

    // End-to-end CLI `--from-m3u` abort-without-writing on unmatched paths.
    let bad_m3u = mount.path().join("bad_cli.m3u");
    fs::write(
        &bad_m3u,
        "music/Electronic/Album One/01. Morning Light.flac\nmusic/nope.flac\n",
    )
    .unwrap();
    let cli_bad_m3u = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "set",
        "ShouldNotExist",
        "--from-m3u",
        bad_m3u.to_str().unwrap(),
        "--no-backup",
    ])
    .unwrap();
    let mut bad_out = Vec::new();
    let err = run(cli_bad_m3u, &mut bad_out).unwrap_err();
    assert!(matches!(err, Error::UnmatchedM3uPaths { .. }));
    assert!(!list_file_path(mount.path(), 1_048_858).exists());

    // End-to-end CLI `--from-m3u` success writes checksum-valid playlist + PlayListN_Sort.
    let good_m3u = mount.path().join("good_cli.m3u8");
    fs::write(
        &good_m3u,
        "#EXTM3U\n/music/Jazz/Sample Quartet/01. Blue Room.flac\nmusic\\Electronic\\Album One\\01. Morning Light.flac\n",
    )
    .unwrap();
    let cli_good_m3u = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "set",
        "FromM3U",
        "--from-m3u",
        good_m3u.to_str().unwrap(),
        "--no-backup",
    ])
    .unwrap();
    let mut good_out = Vec::new();
    run(cli_good_m3u, &mut good_out).expect("cli set --from-m3u");
    let detail = show_playlist(mount.path(), "FromM3U").unwrap();
    assert_eq!(detail.id, 1_048_858);
    assert!(detail.crc_valid);
    assert_eq!(
        detail.tracks.iter().map(|t| t.track_id).collect::<Vec<_>>(),
        vec![1002, 1001]
    );
}

#[test]
fn memdb_multi_page_slotted_indexing() {
    let mut b = SyntheticMemDbBuilder::new();
    b.add_folder(1, u32::MAX, "/dev/rd0");
    b.add_folder(2, 1, "music");
    // Allocate a second data page (page = 1) so records live at offset `(1 + 1) * 0x4000`.
    let second_page = b.add_page();
    assert_eq!(second_page, 1);
    b.add_folder(3, 2, "Classical");
    b.add_entity_str(5, 10, "Ensemble Alpha", false);
    b.add_entity_str(6, 10, "Suite No. 1", false);
    b.add_track(
        5001,
        3,
        0,
        10,
        10,
        10,
        0,
        "01. Prelude.flac",
        "Prelude",
        false,
    );

    let db = MemDb::parse(&b.build()).expect("parse multi-page MemDB");
    let t = db.get(5001).expect("track on data page 1");
    assert_eq!(t.path, "music/Classical/01. Prelude.flac");
    assert_eq!(t.artist, "Ensemble Alpha");
    assert_eq!(t.album, "Suite No. 1");
}

#[test]
fn valid_crc_wrong_container_in_sort_file_is_rejected() {
    let mount = setup_synthetic_mount("wrong-sort-container");

    // Place a checksum-valid LISTN file at PlayListN_Sort.
    let bogus_sort = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[1001, 1002], 0x31)
        .encode()
        .unwrap();
    fs::write(sort_path(mount.path()), &bogus_sort).unwrap();

    // `list` surfaces the invalid sort index and must NOT treat track IDs as playlists.
    let report = list_playlists(mount.path()).unwrap();
    assert!(report.sort_file.exists);
    assert!(report.sort_file.crc_valid);
    assert!(!report.sort_file.valid);
    assert!(report.sort_file.error.is_some());
    assert!(
        !report.playlists.iter().any(|p| p.id == 1001),
        "track IDs from misplaced LISTN must not appear as playlists"
    );
    assert!(report.playlists.iter().all(|p| p.orphan));

    // `set` aborts via fail-closed preflight before writing or creating any new playlist.
    let set_err = set_playlist(
        mount.path(),
        "NewList",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(set_err, Error::PreflightFailed { .. }));
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), bogus_sort);

    // Even with `--force`, a corrupt/wrong-container PlayListN_Sort is still rejected.
    let forced_set_err = set_playlist(
        mount.path(),
        "NewList",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: true,
            force: true,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(forced_set_err, Error::InvalidHeat(_)));
    assert!(!list_file_path(mount.path(), 1_048_858).exists());

    // `delete` aborts before deleting the playlist file (both normal preflight and `--force`).
    let del_err = delete_playlist(
        mount.path(),
        "MIX_A",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(del_err, Error::PreflightFailed { .. }));
    assert!(list_file_path(mount.path(), USER_MIN_ID).exists());
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), bogus_sort);

    let forced_del_err = delete_playlist(
        mount.path(),
        "MIX_A",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: true,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(forced_del_err, Error::InvalidHeat(_)));
    assert!(list_file_path(mount.path(), USER_MIN_ID).exists());

    // Valid-CRC sort header with wrong entry type/flag (track entry instead of (19, 0)) is also rejected.
    let bad_entry_sort = HeatFile {
        playlist_id: SORT_PLAYLIST_ID,
        record_type: RECORD_TYPE_SORT,
        name: SORT_PLAYLIST_NAME.to_owned(),
        entries: vec![HeatEntry {
            id: USER_MIN_ID,
            entry_type: ENTRY_TYPE_TRACK,
            flag: 0,
        }],
        header_crc: 0,
        payload_crc: 0,
        header_crc_valid: true,
        payload_crc_valid: true,
        count_matches: true,
    }
    .encode()
    .unwrap();
    fs::write(sort_path(mount.path()), &bad_entry_sort).unwrap();
    let report2 = list_playlists(mount.path()).unwrap();
    assert!(report2.sort_file.crc_valid);
    assert!(!report2.sort_file.valid);
    assert!(report2.sort_file.error.is_some());
    assert!(matches!(
        delete_playlist(
            mount.path(),
            "MIX_A",
            &mut DeleteOptions {
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
}

#[test]
fn competing_numeric_id_and_name_reports_ambiguity_and_supports_explicit_selectors() {
    let mount = setup_synthetic_mount("ambiguous-id-name");

    // Pre-existing on-device playlist LISTN_1048858 whose display name collides with existing ID 1048834 (MIX_A).
    let colliding = HeatFile::new_playlist(1_048_858, USER_MIN_ID.to_string(), &[1003], 0x31)
        .encode()
        .unwrap();
    fs::write(list_file_path(mount.path(), 1_048_858), colliding).unwrap();
    let sort = HeatFile::new_sort(&[1_048_858, USER_MIN_ID, 1_048_577])
        .encode()
        .unwrap();
    fs::write(sort_path(mount.path()), sort).unwrap();

    // Ambiguous target must be rejected for both `show` and `delete`, leaving both files intact.
    let show_err = show_playlist(mount.path(), &USER_MIN_ID.to_string()).unwrap_err();
    assert!(matches!(
        show_err,
        Error::AmbiguousPlaylist { ref matches, .. } if matches.len() == 2
    ));
    let del_err = delete_playlist(
        mount.path(),
        &USER_MIN_ID.to_string(),
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    match &del_err {
        Error::AmbiguousPlaylist { matches, .. } => {
            assert_eq!(
                matches,
                &vec![
                    (USER_MIN_ID, "MIX_A".to_owned()),
                    (1_048_858, USER_MIN_ID.to_string()),
                ]
            );
        }
        other => panic!("expected AmbiguousPlaylist, got {other:?}"),
    }
    let msg = del_err.to_string();
    assert!(msg.contains(&format!("id:{USER_MIN_ID}")));
    assert!(msg.contains("id:1048858"));
    assert!(list_file_path(mount.path(), USER_MIN_ID).exists());
    assert!(list_file_path(mount.path(), 1_048_858).exists());

    // System playlist whose own name equals its filename (`LISTN_1048577`) is NOT ambiguous.
    let sys_detail = show_playlist(mount.path(), "LISTN_1048577").unwrap();
    assert_eq!(sys_detail.id, 1_048_577);

    // Explicit `name:<NAME>` deletes the playlist named "1048834" (ID 1048858), leaving MIX_A (ID 1048834) intact.
    let del_by_name = delete_playlist(
        mount.path(),
        &format!("name:{USER_MIN_ID}"),
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap();
    assert_eq!(del_by_name.playlist_id, 1_048_858);
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
    assert!(list_file_path(mount.path(), USER_MIN_ID).exists());

    // Explicit `id:<ID>` unambiguously targets MIX_A (ID 1048834).
    let mix = show_playlist(mount.path(), &format!("id:{USER_MIN_ID}")).unwrap();
    assert_eq!(mix.id, USER_MIN_ID);
    assert_eq!(mix.name, "MIX_A");
}

#[test]
fn concurrent_cli_writers_serialize_without_id_collisions_or_lost_updates() {
    let mount = setup_synthetic_mount("concurrent-writers");
    let bin = env!("CARGO_BIN_EXE_ltos-playlist");

    // Spawn 6 overlapping `set` processes, each with its own distinct TMPDIR/TEMP/TMP,
    // verifying lock identity belongs to the mount rather than the caller's temp directory.
    let mut temp_dirs = Vec::new();
    let mut children = Vec::new();
    for i in 0..6 {
        let child_tmp = TempDir::new(&format!("concurrent-tmp-{i}"));
        let child = ProcessCommand::new(bin)
            .env("TMPDIR", child_tmp.path())
            .env("TEMP", child_tmp.path())
            .env("TMP", child_tmp.path())
            .env_remove("LTOS_MOUNT")
            .args([
                "--mount",
                mount.path().to_str().unwrap(),
                "set",
                &format!("Concurrent_{i}"),
                "--ids",
                "1001,1002",
                "--no-backup",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ltos-playlist set");
        temp_dirs.push(child_tmp);
        children.push((i, child));
    }

    for (i, child) in children {
        let output = child.wait_with_output().expect("wait child");
        assert!(
            output.status.success(),
            "Concurrent_{i} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let report = list_playlists(mount.path()).unwrap();
    assert!(report.sort_file.valid);
    for i in 0..6 {
        let name = format!("Concurrent_{i}");
        let found: Vec<_> = report.playlists.iter().filter(|p| p.name == name).collect();
        assert_eq!(found.len(), 1, "expected exactly 1 playlist named {name}");
        assert!(found[0].crc_valid);
        assert!(!found[0].orphan);
        assert!(!found[0].missing_file);
    }

    // Race `delete` of Concurrent_0..Concurrent_2 against `set` of Concurrent_6..Concurrent_8.
    let mut mixed = Vec::new();
    for i in 0..3 {
        let del_tmp = TempDir::new(&format!("concurrent-del-tmp-{i}"));
        let add_tmp = TempDir::new(&format!("concurrent-add-tmp-{i}"));
        let del = ProcessCommand::new(bin)
            .env("TMPDIR", del_tmp.path())
            .env("TEMP", del_tmp.path())
            .env("TMP", del_tmp.path())
            .env_remove("LTOS_MOUNT")
            .args([
                "--mount",
                mount.path().to_str().unwrap(),
                "delete",
                &format!("Concurrent_{i}"),
                "--no-backup",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn delete");
        let add = ProcessCommand::new(bin)
            .env("TMPDIR", add_tmp.path())
            .env("TEMP", add_tmp.path())
            .env("TMP", add_tmp.path())
            .env_remove("LTOS_MOUNT")
            .args([
                "--mount",
                mount.path().to_str().unwrap(),
                "set",
                &format!("Concurrent_{}", i + 6),
                "--ids",
                "1003",
                "--no-backup",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn set");
        temp_dirs.push(del_tmp);
        temp_dirs.push(add_tmp);
        mixed.push(del);
        mixed.push(add);
    }
    for child in mixed {
        let output = child.wait_with_output().expect("wait mixed child");
        assert!(
            output.status.success(),
            "mixed concurrent op failed: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let final_report = list_playlists(mount.path()).unwrap();
    assert!(final_report.sort_file.valid);
    assert!(final_report.playlists.iter().all(|p| !p.missing_file));
    assert!(final_report.playlists.iter().all(|p| p.crc_valid));
    for i in 0..3 {
        let deleted_name = format!("Concurrent_{i}");
        assert!(
            !final_report
                .playlists
                .iter()
                .any(|p| p.name == deleted_name),
            "{deleted_name} should be deleted"
        );
    }
    for i in 3..9 {
        let live_name = format!("Concurrent_{i}");
        assert!(
            final_report
                .playlists
                .iter()
                .any(|p| p.name == live_name && !p.orphan),
            "{live_name} should exist in PlayListN_Sort"
        );
    }
}

struct ObstructAfterBackupWriter<F: FnMut()> {
    buf: Vec<u8>,
    obstructed: bool,
    obstruct: F,
}

impl<F: FnMut()> ObstructAfterBackupWriter<F> {
    fn new(obstruct: F) -> Self {
        Self {
            buf: Vec::new(),
            obstructed: false,
            obstruct,
        }
    }
}

impl<F: FnMut()> Write for ObstructAfterBackupWriter<F> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.obstructed
            && std::str::from_utf8(&self.buf).is_ok_and(|s| s.contains("Backup saved to: "))
        {
            self.obstructed = true;
            (self.obstruct)();
        }
        Ok(())
    }
}

#[test]
fn cli_announces_backup_before_failing_device_write_and_preserves_originals() {
    // Uses privilege-independent EISDIR obstructions (replacing the target path with a directory
    // right after backup announcement) so this test works identically as root or non-root on any OS.
    let mount = setup_synthetic_mount("backup-on-fail");
    let backups = TempDir::new("backup-on-fail-dest");
    let orig_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    // 1. Failing `set`: obstruct the newly allocated target path with a directory right after backup.
    let set_target = list_file_path(mount.path(), 1_048_858);
    let mut set_out = ObstructAfterBackupWriter::new(|| {
        fs::create_dir(&set_target).expect("obstruct LISTN_1048858 with directory");
    });
    let cli_set = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "set",
        "NewList",
        "--ids",
        "1003",
    ])
    .unwrap();
    let set_res = run_with_backup_root(cli_set, &mut set_out, Some(backups.path()));
    let _ = fs::remove_dir(&set_target);

    assert!(set_res.is_err(), "set rename onto directory must fail");
    let set_stdout = String::from_utf8(set_out.buf).unwrap();
    let set_backup_line = set_stdout
        .lines()
        .find_map(|l| l.strip_prefix("Backup saved to: "))
        .expect("set must announce backup path before failing write");
    assert!(
        Path::new(set_backup_line)
            .join("Playlist")
            .join("PlayListN_Sort")
            .exists()
    );
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);

    // 2. Failing `delete`: obstruct PlayListN_Sort with a directory right after backup so the
    //    real OS rename fails AND rollback restores LISTN_1048834 byte-for-byte.
    let sort_target = sort_path(mount.path());
    let mut del_out = ObstructAfterBackupWriter::new(|| {
        fs::remove_file(&sort_target).expect("remove sort file before obstructing");
        fs::create_dir(&sort_target).expect("obstruct PlayListN_Sort with directory");
    });
    let cli_del = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "delete",
        "MIX_A",
    ])
    .unwrap();
    let del_res = run_with_backup_root(cli_del, &mut del_out, Some(backups.path()));
    let _ = fs::remove_dir(&sort_target);

    assert!(
        del_res.is_err(),
        "delete sort rename onto directory must fail"
    );
    let del_stdout = String::from_utf8(del_out.buf).unwrap();
    let del_backup_line = del_stdout
        .lines()
        .find_map(|l| l.strip_prefix("Backup saved to: "))
        .expect("delete must announce backup path before failing write");
    assert!(
        Path::new(del_backup_line)
            .join("Playlist")
            .join("PlayListN_Sort")
            .exists()
    );
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );

    // Restore PlayListN_Sort for step 3 (`sync`).
    fs::write(&sort_target, &orig_sort).unwrap();

    // 3. Failing `sync`: obstruct PlayListN_Sort right after backup announcement so sync rolls back
    //    both the newly created playlist and the updated MIX_A playlist byte-for-byte.
    let m3u_dir = TempDir::new("backup-on-fail-sync-m3u");
    fs::write(
        m3u_dir.path().join("MIX_A.m3u"),
        "music/测试/02. Starlight.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("BrandNew.m3u8"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    let mut sync_out = ObstructAfterBackupWriter::new(|| {
        fs::remove_file(&sort_target).expect("remove sort file before obstructing sync");
        fs::create_dir(&sort_target).expect("obstruct PlayListN_Sort for sync");
    });
    let cli_sync = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "sync",
        m3u_dir.path().to_str().unwrap(),
    ])
    .unwrap();
    let sync_res = run_with_backup_root(cli_sync, &mut sync_out, Some(backups.path()));
    let _ = fs::remove_dir(&sort_target);

    assert!(
        sync_res.is_err(),
        "sync sort rename onto directory must fail"
    );
    let sync_stdout = String::from_utf8(sync_out.buf).unwrap();
    let sync_backup_line = sync_stdout
        .lines()
        .find_map(|l| l.strip_prefix("Backup saved to: "))
        .expect("sync must announce backup path before failing write");
    assert!(
        Path::new(sync_backup_line)
            .join("Playlist")
            .join("PlayListN_Sort")
            .exists()
    );
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
}

struct FailingWriter {
    fail_on_flush_only: bool,
}

impl Write for FailingWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.fail_on_flush_only {
            Ok(data.len())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated closed stdout on write",
            ))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "simulated closed stdout on flush",
        ))
    }
}

#[test]
fn cli_propagates_backup_announcement_error_without_mutating_device() {
    let mount = setup_synthetic_mount("backup-notify-err");
    let backups = TempDir::new("backup-notify-err-dest");
    let m3u_dir = TempDir::new("backup-notify-err-m3u");
    fs::write(
        m3u_dir.path().join("MIX_A.m3u"),
        "music/测试/02. Starlight.flac\n",
    )
    .unwrap();
    let orig_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    for fail_on_flush_only in [false, true] {
        let mut writer = FailingWriter { fail_on_flush_only };
        let cli_set = Cli::try_parse_from([
            "ltos-playlist",
            "--mount",
            mount.path().to_str().unwrap(),
            "set",
            "MIX_A",
            "--ids",
            "1003",
        ])
        .unwrap();
        let err = run_with_backup_root(cli_set, &mut writer, Some(backups.path())).unwrap_err();
        assert!(matches!(err, Error::Io { .. }));
        assert_eq!(
            fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
            orig_mix
        );
        assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);

        let mut del_writer = FailingWriter { fail_on_flush_only };
        let cli_del = Cli::try_parse_from([
            "ltos-playlist",
            "--mount",
            mount.path().to_str().unwrap(),
            "delete",
            "MIX_A",
        ])
        .unwrap();
        let del_err =
            run_with_backup_root(cli_del, &mut del_writer, Some(backups.path())).unwrap_err();
        assert!(matches!(del_err, Error::Io { .. }));
        assert_eq!(
            fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
            orig_mix
        );
        assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);

        let mut sync_writer = FailingWriter { fail_on_flush_only };
        let cli_sync = Cli::try_parse_from([
            "ltos-playlist",
            "--mount",
            mount.path().to_str().unwrap(),
            "sync",
            m3u_dir.path().to_str().unwrap(),
        ])
        .unwrap();
        let sync_err =
            run_with_backup_root(cli_sync, &mut sync_writer, Some(backups.path())).unwrap_err();
        assert!(matches!(sync_err, Error::Io { .. }));
        assert_eq!(
            fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
            orig_mix
        );
        assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);
    }
}

#[test]
fn set_with_duplicate_existing_names_gives_actionable_error() {
    let mount = setup_synthetic_mount("dup-set-name");

    // Two existing playlists both named "MIX_A" (ID 1048834 and ID 1048858).
    let dup = HeatFile::new_playlist(1_048_858, "MIX_A".to_owned(), &[1003], 0x31)
        .encode()
        .unwrap();
    fs::write(list_file_path(mount.path(), 1_048_858), dup).unwrap();
    let sort = HeatFile::new_sort(&[1_048_858, USER_MIN_ID, 1_048_577])
        .encode()
        .unwrap();
    fs::write(sort_path(mount.path()), sort).unwrap();

    let err = set_playlist(
        mount.path(),
        "MIX_A",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();

    match &err {
        Error::DuplicatePlaylistName { name, ids } => {
            assert_eq!(name, "MIX_A");
            assert_eq!(ids, &vec![USER_MIN_ID, 1_048_858]);
        }
        other => panic!("expected DuplicatePlaylistName, got {other:?}"),
    }
    let msg = err.to_string();
    assert!(msg.contains("ltos-playlist delete id:<ID>"));
    assert!(
        !msg.contains("specify an explicit id:<ID> or name:<NAME>"),
        "set error must not mislead users into running `set id:...`: {msg}"
    );

    // Following the guidance (`delete id:1048858`) unblocks `set MIX_A`.
    delete_playlist(
        mount.path(),
        "id:1048858",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap();
    let ok = set_playlist(
        mount.path(),
        "MIX_A",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap();
    assert!(!ok.created);
    assert_eq!(ok.playlist_id, USER_MIN_ID);
}

#[test]
fn mount_auto_detection_and_ltos_mount_env_var() {
    let volumes = TempDir::new("fake-volumes");

    // Partial volumes lacking either MemDB or PlayListN_Sort must be ignored.
    let only_memdb = volumes.path().join("OnlyMemDB");
    fs::create_dir_all(only_memdb.join("MEDIA_SYSTEM")).unwrap();
    fs::write(only_memdb.join("MEDIA_SYSTEM").join("MemDB"), b"stub").unwrap();

    let only_sort = volumes.path().join("OnlySort");
    fs::create_dir_all(only_sort.join("Playlist")).unwrap();
    fs::write(only_sort.join("Playlist").join("PlayListN_Sort"), b"stub").unwrap();

    // 0 matching volumes -> clear error asking for --mount / LTOS_MOUNT.
    let err0 = resolve_mount_with_scan_root(None, Some(volumes.path())).unwrap_err();
    assert!(matches!(err0, Error::MountResolution(_)));
    assert!(err0.to_string().contains("--mount"));
    assert!(err0.to_string().contains("LTOS_MOUNT"));

    // Platform without auto-scan (`scan_root = None`) -> clear error asking for --mount.
    let err_no_scan = resolve_mount_with_scan_root(None, None).unwrap_err();
    assert!(matches!(err_no_scan, Error::MountResolution(_)));
    assert!(err_no_scan.to_string().contains("--mount"));

    // Empty explicit mount -> rejected cleanly.
    let err_empty =
        resolve_mount_with_scan_root(Some(Path::new("")), Some(volumes.path())).unwrap_err();
    assert!(matches!(err_empty, Error::MountResolution(_)));

    // 1 matching volume -> auto-detected cleanly.
    let dap1 = volumes.path().join("DAP_A");
    fs::create_dir_all(dap1.join("MEDIA_SYSTEM")).unwrap();
    fs::create_dir_all(dap1.join("Playlist")).unwrap();
    fs::write(dap1.join("MEDIA_SYSTEM").join("MemDB"), b"stub").unwrap();
    fs::write(dap1.join("Playlist").join("PlayListN_Sort"), b"stub").unwrap();

    let detected = resolve_mount_with_scan_root(None, Some(volumes.path())).unwrap();
    assert_eq!(detected, dap1);

    // 2 matching volumes -> clear ambiguity error listing both paths.
    let dap2 = volumes.path().join("DAP_B");
    fs::create_dir_all(dap2.join("MEDIA_SYSTEM")).unwrap();
    fs::create_dir_all(dap2.join("Playlist")).unwrap();
    fs::write(dap2.join("MEDIA_SYSTEM").join("MemDB"), b"stub").unwrap();
    fs::write(dap2.join("Playlist").join("PlayListN_Sort"), b"stub").unwrap();

    let err2 = resolve_mount_with_scan_root(None, Some(volumes.path())).unwrap_err();
    let msg2 = err2.to_string();
    assert!(matches!(err2, Error::MountResolution(_)));
    assert!(msg2.contains("DAP_A"));
    assert!(msg2.contains("DAP_B"));
    assert!(msg2.contains("--mount"));

    // Subprocess CLI test for LTOS_MOUNT env var.
    let live_mount = setup_synthetic_mount("env-mount");
    let bin = env!("CARGO_BIN_EXE_ltos-playlist");
    let output = ProcessCommand::new(bin)
        .env("LTOS_MOUNT", live_mount.path())
        .args(["check", "--json"])
        .output()
        .expect("run ltos-playlist check with LTOS_MOUNT");
    assert!(
        output.status.success(),
        "check via LTOS_MOUNT failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["ok"], true);
}

#[test]
fn check_subcommand_reports_models_without_reading_sensitive_system_files() {
    let mount = setup_synthetic_mount("check-cmd");
    let sys_dir = mount.path().join("SYSTEM");
    fs::create_dir_all(&sys_dir).unwrap();

    // Populate sensitive-looking marker files with sentinel contents AND unknown filename-prefix
    // sentinels that MUST NEVER be read or emitted.
    let content_sentinels = [
        "SECRET_DEVICE_ID_VALUE",
        "SECRET_SERIAL_LSN_VALUE",
        "AA:BB:CC:DD:EE:FF",
        "SECRET_LHW_VALUE",
    ];
    let prefix_sentinels = ["PRIVATE-TAG", "OWNER_SECRET", "UNKNOWN99"];
    fs::write(sys_dir.join("PAWTOUCH2-ID"), content_sentinels[0]).unwrap();
    fs::write(sys_dir.join("PAWTOUCH2-LSN"), content_sentinels[1]).unwrap();
    fs::write(sys_dir.join("PAWTOUCH2-MAC"), content_sentinels[2]).unwrap();
    fs::write(sys_dir.join("PAW6K-LHW"), content_sentinels[3]).unwrap();
    fs::write(sys_dir.join("PRIVATE-TAG-LSN"), "private").unwrap();
    fs::write(sys_dir.join("OWNER_SECRET-ID"), "private").unwrap();
    fs::write(sys_dir.join("UNKNOWN99-MAC"), "private").unwrap();
    fs::write(sys_dir.join("AppUpgradeVer.log"), "ignored").unwrap();
    fs::write(sys_dir.join("._PAW6K-ID"), "appledouble").unwrap();

    assert_eq!(
        detect_system_model_markers(mount.path()),
        vec!["PAW6K".to_owned(), "PAWTOUCH2".to_owned()]
    );

    // 1. Healthy check (human + JSON).
    let mut human_out = Vec::new();
    let cli_human = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "check",
    ])
    .unwrap();
    run(cli_human, &mut human_out).expect("healthy check passes");
    let human_str = String::from_utf8(human_out).unwrap();
    assert!(human_str.contains("PAW6K, PAWTOUCH2"));
    assert!(human_str.contains("preflight check passed"));
    for secret in content_sentinels.iter().chain(prefix_sentinels.iter()) {
        assert!(!human_str.contains(secret), "leaked sentinel: {secret}");
    }
    assert!(!human_str.contains("-ID"));
    assert!(!human_str.contains("-LSN"));
    assert!(!human_str.contains("-MAC"));

    let mut json_out = Vec::new();
    let cli_json = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "check",
        "--json",
    ])
    .unwrap();
    run(cli_json, &mut json_out).expect("healthy check --json passes");
    let json_str = String::from_utf8(json_out).unwrap();
    let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(
        val["detected_models"],
        serde_json::json!(["PAW6K", "PAWTOUCH2"])
    );
    assert_eq!(val["memdb"]["valid"], true);
    assert_eq!(val["memdb"]["track_count"], 3);
    assert_eq!(val["sort_file"]["valid"], true);
    assert!(val["issues"].as_array().unwrap().is_empty());
    for secret in content_sentinels.iter().chain(prefix_sentinels.iter()) {
        assert!(
            !json_str.contains(secret),
            "leaked sentinel in json: {secret}"
        );
    }

    // 2. Introduce BOTH an unresolved track ID AND a corrupted CRC on another playlist + dangling sort ID.
    let stale_user =
        HeatFile::new_playlist(1_048_858, "StaleList".to_owned(), &[1001, 999_999], 0x41)
            .encode()
            .unwrap();
    fs::write(list_file_path(mount.path(), 1_048_858), stale_user).unwrap();

    let mut corrupt_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    corrupt_mix[0x220] ^= 0xAA;
    fs::write(list_file_path(mount.path(), USER_MIN_ID), corrupt_mix).unwrap();

    let sort_with_dangling = HeatFile::new_sort(&[USER_MIN_ID, 1_048_858, 1_048_899, 1_048_577])
        .encode()
        .unwrap();
    fs::write(sort_path(mount.path()), sort_with_dangling).unwrap();

    let mut fail_json_out = Vec::new();
    let cli_fail_json = Cli::try_parse_from([
        "ltos-playlist",
        "--mount",
        mount.path().to_str().unwrap(),
        "check",
        "--json",
    ])
    .unwrap();
    let err = run(cli_fail_json, &mut fail_json_out).unwrap_err();
    assert!(matches!(
        err,
        Error::PreflightFailed {
            write_aborted: false,
            ..
        }
    ));

    let fail_json_str = String::from_utf8(fail_json_out).unwrap();
    let fail_val: serde_json::Value = serde_json::from_str(&fail_json_str).unwrap();
    assert_eq!(fail_val["ok"], false);
    assert_eq!(
        fail_val["detected_models"],
        serde_json::json!(["PAW6K", "PAWTOUCH2"])
    );
    let issues = fail_val["issues"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|i| i.as_str().unwrap().contains("999999")),
        "missing unresolved track ID issue: {issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|i| i.as_str().unwrap().contains("payload CRC-32 mismatch")),
        "missing CRC mismatch issue: {issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|i| i.as_str().unwrap().contains("LISTN_1048899")),
        "missing dangling PlayListN_Sort issue: {issues:?}"
    );
    for secret in content_sentinels.iter().chain(prefix_sentinels.iter()) {
        assert!(!fail_json_str.contains(secret));
        assert!(!err.to_string().contains(secret));
    }
}

#[test]
fn malformed_noncanonical_and_case_aliased_listn_files_fail_closed_with_zero_writes() {
    // 1. Malformed `Playlist/LISTN_broken` fails check & blocks all writes with zero mutations.
    let mount = setup_synthetic_mount("malformed-listn");
    let backups = TempDir::new("malformed-listn-backups");
    let m3u_dir = TempDir::new("malformed-listn-m3u");
    fs::write(
        m3u_dir.path().join("Fresh.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    let broken_path = mount.path().join("Playlist").join("LISTN_broken");
    fs::write(&broken_path, b"corrupt junk").unwrap();
    let orig_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    let report = verify_mount(mount.path());
    assert!(!report.ok);
    assert_eq!(report.invalid_list_files.len(), 1);
    assert_eq!(report.invalid_list_files[0].file_name, "LISTN_broken");
    assert!(report.issues.iter().any(|i| i.contains("LISTN_broken")));

    assert!(matches!(
        set_playlist(
            mount.path(),
            "Fresh",
            &[1001],
            &mut SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: false,
                force: false,
                backup_root: Some(backups.path()),
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert!(matches!(
        delete_playlist(
            mount.path(),
            "MIX_A",
            &mut DeleteOptions {
                dry_run: false,
                no_backup: false,
                force: false,
                backup_root: Some(backups.path()),
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert!(matches!(
        sync_playlists(
            mount.path(),
            m3u_dir.path(),
            &mut SyncOptions {
                prune: false,
                dry_run: false,
                no_backup: false,
                force: false,
                backup_root: Some(backups.path()),
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);
    assert!(!list_file_path(mount.path(), 1_048_858).exists());

    // 2. Non-canonical leading-zero alias (`LISTN_01048834`) alongside `LISTN_1048834` fails closed
    //    and blocks even `--force` mutation of colliding ID 1048834.
    fs::remove_file(&broken_path).unwrap();
    let leading_zero = mount.path().join("Playlist").join("LISTN_01048834");
    let alias_bytes = HeatFile::new_playlist(USER_MIN_ID, "ALIAS".to_owned(), &[1003], 0x41)
        .encode()
        .unwrap();
    fs::write(&leading_zero, &alias_bytes).unwrap();

    let alias_report = verify_mount(mount.path());
    assert!(!alias_report.ok);
    assert!(
        alias_report
            .issues
            .iter()
            .any(|i| i.contains("LISTN_01048834"))
    );

    assert!(matches!(
        set_playlist(
            mount.path(),
            "MIX_A",
            &[1003],
            &mut SetOptions {
                placement: SortPlacement::KeepOrTop,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    // Even with --force, colliding alias for ID 1048834 refuses to overwrite/mask it.
    assert!(matches!(
        set_playlist(
            mount.path(),
            "MIX_A",
            &[1003],
            &mut SetOptions {
                placement: SortPlacement::KeepOrTop,
                dry_run: false,
                no_backup: true,
                force: true,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::InvalidHeat(ref msg)) if msg.contains("LISTN_01048834")
    ));
    assert_eq!(fs::read(&leading_zero).unwrap(), alias_bytes);
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );

    // 3. Case alias (`listn_1048858`) at the next allocatable ID fails closed AND cannot be
    //    clobbered by a create even on case-insensitive filesystems under `--force`.
    fs::remove_file(&leading_zero).unwrap();
    let case_alias = mount.path().join("Playlist").join("listn_1048858");
    let hidden_bytes = HeatFile::new_playlist(1_048_858, "HiddenCase".to_owned(), &[1002], 0x41)
        .encode()
        .unwrap();
    fs::write(&case_alias, &hidden_bytes).unwrap();

    let case_report = verify_mount(mount.path());
    assert!(!case_report.ok);
    assert!(
        case_report
            .issues
            .iter()
            .any(|i| i.contains("listn_1048858"))
    );
    assert!(matches!(
        set_playlist(
            mount.path(),
            "Fresh",
            &[1001],
            &mut SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    // ID allocator skips 1048858 so even `--force` create allocates 1048859 without clobbering listn_1048858.
    assert_eq!(allocate_next_playlist_id(mount.path()).unwrap(), 1_048_859);
    let forced_create = set_playlist(
        mount.path(),
        "Fresh",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: true,
            force: true,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("forced create allocates 1048859");
    assert_eq!(forced_create.playlist_id, 1_048_859);
    assert_eq!(fs::read(&case_alias).unwrap(), hidden_bytes);
}

#[test]
fn preflight_blocks_writes_with_zero_mutations_and_force_recovers_broken_playlists() {
    let mount = setup_synthetic_mount("preflight-force");
    let backups = TempDir::new("preflight-force-backups");
    let m3u_dir = TempDir::new("preflight-force-m3u");
    fs::create_dir_all(mount.path().join("SYSTEM")).unwrap();
    fs::write(mount.path().join("SYSTEM").join("PAWTOUCH2-LHW"), "hw").unwrap();

    fs::write(
        m3u_dir.path().join("MIX_A.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    // Corrupt MIX_A CRC on disk.
    let mix_path = list_file_path(mount.path(), USER_MIN_ID);
    let mut bad_mix = fs::read(&mix_path).unwrap();
    bad_mix[0x220] ^= 0x55;
    fs::write(&mix_path, &bad_mix).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    // 1. `set`, `delete`, `sync` (without --force) ALL abort with PreflightFailed, zero backups, zero writes.
    let set_err = set_playlist(
        mount.path(),
        "Fresh",
        &[1001],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(
        set_err,
        Error::PreflightFailed {
            write_aborted: true,
            ..
        }
    ));
    assert!(set_err.to_string().contains("PAWTOUCH2"));
    assert!(set_err.to_string().contains("--force"));

    let del_err = delete_playlist(
        mount.path(),
        "MIX_A",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(
        del_err,
        Error::PreflightFailed {
            write_aborted: true,
            ..
        }
    ));

    let sync_err = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(
        sync_err,
        Error::PreflightFailed {
            write_aborted: true,
            ..
        }
    ));

    // Zero backups and zero writes occurred.
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);
    assert_eq!(fs::read(&mix_path).unwrap(), bad_mix);
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);
    assert!(!list_file_path(mount.path(), 1_048_858).exists());

    // Dry-run without --force also fails closed on preflight; --force --dry-run previews cleanly.
    let dry_blocked = set_playlist(
        mount.path(),
        "MIX_A",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: true,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(
        dry_blocked,
        Error::PreflightFailed {
            write_aborted: true,
            ..
        }
    ));

    let dry_forced = set_playlist(
        mount.path(),
        "MIX_A",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: true,
            no_backup: false,
            force: true,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .expect("set --force --dry-run previews recovery without writing");
    assert!(dry_forced.dry_run);
    assert!(dry_forced.backup_dir.is_none());
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);
    assert_eq!(fs::read(&mix_path).unwrap(), bad_mix);

    // 2. `set --force` repairs the broken playlist -> preflight passes again.
    let repaired = set_playlist(
        mount.path(),
        "MIX_A",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: false,
            force: true,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .expect("set --force repairs broken playlist");
    assert!(!repaired.created);
    assert!(repaired.backup_dir.is_some());
    assert!(verify_mount(mount.path()).ok);

    // 3. Unresolved track ID in a user playlist also blocks writes until recovered with `--force`.
    let stale_bytes =
        HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[1001, 777_777], 0x41)
            .encode()
            .unwrap();
    fs::write(&mix_path, &stale_bytes).unwrap();
    let stale_err = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(stale_err, Error::PreflightFailed { .. }));
    assert!(stale_err.to_string().contains("777777"));

    // `sync --force` overwrites MIX_A with resolved tracks -> device is healthy again.
    let synced = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: true,
            force: true,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("sync --force recovers stale playlist");
    assert_eq!(synced.updated.len(), 1);
    assert!(verify_mount(mount.path()).ok);

    // 4. Completely unparseable (garbage) user LISTN_* can be deleted via `delete id:<ID> --force`.
    let garbage_id = 1_048_860;
    let garbage_path = list_file_path(mount.path(), garbage_id);
    fs::write(&garbage_path, b"NOT_A_HEAT_FILE").unwrap();
    let sort_with_garbage = HeatFile::new_sort(&[garbage_id, USER_MIN_ID, 1_048_577])
        .encode()
        .unwrap();
    fs::write(sort_path(mount.path()), sort_with_garbage).unwrap();

    assert!(!verify_mount(mount.path()).ok);
    let del_forced = delete_playlist(
        mount.path(),
        &format!("id:{garbage_id}"),
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: true,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("delete id:<ID> --force removes unparseable user playlist");
    assert_eq!(del_forced.playlist_id, garbage_id);
    assert!(del_forced.removed_from_sort);
    assert!(!garbage_path.exists());
    assert!(verify_mount(mount.path()).ok);

    // 5. Removing MEDIA_SYSTEM/MemDB causes set / set --from-m3u / sync to fail closed with zero writes.
    fs::remove_file(memdb_path(mount.path())).unwrap();
    let m3u_file = m3u_dir.path().join("MIX_A.m3u");
    assert!(matches!(
        set_playlist(
            mount.path(),
            "AfterMemDbRemoved",
            &[1001],
            &mut SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert!(matches!(
        set_playlist_from_m3u(
            mount.path(),
            "AfterMemDbRemoved",
            &m3u_file,
            &mut SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert!(matches!(
        sync_playlists(
            mount.path(),
            m3u_dir.path(),
            &mut SyncOptions {
                prune: false,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            },
        ),
        Err(Error::PreflightFailed { .. })
    ));
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
}

#[test]
fn sync_create_update_order_idempotency_and_prune() {
    let mount = setup_synthetic_mount("sync-full");
    let backups = TempDir::new("sync-full-backups");
    let m3u_dir = TempDir::new("sync-full-m3u");

    // Add a second existing user playlist ("KeepMe") and an orphan user playlist ("OrphanKeep")
    // so we can verify non-destructive default vs `--prune`.
    let keep_id = 1_048_835;
    let orphan_id = 1_048_836;
    fs::write(
        list_file_path(mount.path(), keep_id),
        HeatFile::new_playlist(keep_id, "KeepMe".to_owned(), &[1003], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        list_file_path(mount.path(), orphan_id),
        HeatFile::new_playlist(orphan_id, "OrphanKeep".to_owned(), &[1002], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    // Existing sort order: KeepMe, MIX_A, Favorites(1048577).
    fs::write(
        sort_path(mount.path()),
        HeatFile::new_sort(&[keep_id, USER_MIN_ID, 1_048_577])
            .encode()
            .unwrap(),
    )
    .unwrap();

    // Populate M3U directory with unsorted creation order + mixed extensions + ignored files/subdirs.
    fs::write(
        m3u_dir.path().join("Zeta.m3u"),
        "music/测试/02. Starlight.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("Alpha.m3u8"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("Beta.M3U"),
        "music/Jazz/Sample Quartet/01. Blue Room.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("MIX_A.m3u"),
        "music/测试/02. Starlight.flac\nmusic/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    // Non-M3U, dotfiles, and nested subdirectories must all be ignored.
    fs::write(m3u_dir.path().join("notes.txt"), "not a playlist").unwrap();
    fs::write(m3u_dir.path().join("._Alpha.m3u"), "appledouble").unwrap();
    fs::create_dir_all(m3u_dir.path().join("nested")).unwrap();
    fs::write(
        m3u_dir.path().join("nested").join("Nested.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    // 1. Dry-run previews creates & updates with zero writes and zero backups.
    let dry = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: true,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(
        dry.created
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Alpha", "Beta", "Zeta"]
    );
    assert_eq!(dry.updated.len(), 1);
    assert_eq!(dry.updated[0].name, "MIX_A");
    assert!(dry.pruned.is_empty());
    assert!(dry.backup_dir.is_none());
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);

    // 2. Real sync (non-destructive default): 1 backup, deterministic top order for new playlists,
    //    preserved order for existing playlists, KeepMe & OrphanKeep untouched.
    let first = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(!first.dry_run);
    assert!(first.backup_dir.is_some());
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 1);
    assert_eq!(
        first
            .created
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Alpha", "Beta", "Zeta"]
    );
    assert_eq!(first.updated.len(), 1);
    assert_eq!(first.updated[0].name, "MIX_A");
    assert!(first.pruned.is_empty());

    let report = list_playlists(mount.path()).unwrap();
    assert!(report.sort_file.valid);
    let sorted_names: Vec<&str> = report
        .playlists
        .iter()
        .filter(|p| !p.orphan)
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        sorted_names,
        vec!["Alpha", "Beta", "Zeta", "KeepMe", "MIX_A", "LISTN_1048577"]
    );
    // Nested.m3u was NOT synced; OrphanKeep & PLAYING remain intact.
    assert!(!report.playlists.iter().any(|p| p.name == "Nested"));
    assert!(
        report
            .playlists
            .iter()
            .any(|p| p.name == "OrphanKeep" && p.orphan)
    );
    assert!(
        report
            .playlists
            .iter()
            .any(|p| p.name == "PLAYING" && p.orphan)
    );
    assert!(verify_mount(mount.path()).ok);

    // 3. Idempotency: running sync again writes nothing and creates NO extra backup.
    let sort_before_second = fs::read(sort_path(mount.path())).unwrap();
    let second = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(second.created.is_empty());
    assert!(second.updated.is_empty());
    assert!(second.pruned.is_empty());
    assert!(!second.sort_updated);
    assert_eq!(second.unchanged.len(), 4);
    assert!(second.backup_dir.is_none());
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 1);
    assert_eq!(
        fs::read(sort_path(mount.path())).unwrap(),
        sort_before_second
    );

    // 4. Add a new playlist ("Delta") and edit an existing one ("Beta"):
    //    Delta goes to top; Beta keeps its existing position!
    fs::write(
        m3u_dir.path().join("Delta.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("Beta.M3U"),
        "music/Jazz/Sample Quartet/01. Blue Room.flac\nmusic/测试/02. Starlight.flac\n",
    )
    .unwrap();

    let third = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert_eq!(third.created.len(), 1);
    assert_eq!(third.created[0].name, "Delta");
    assert_eq!(third.updated.len(), 1);
    assert_eq!(third.updated[0].name, "Beta");
    assert_eq!(third.unchanged.len(), 3);

    let report3 = list_playlists(mount.path()).unwrap();
    let sorted_names3: Vec<&str> = report3
        .playlists
        .iter()
        .filter(|p| !p.orphan)
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        sorted_names3,
        vec![
            "Delta",
            "Alpha",
            "Beta",
            "Zeta",
            "KeepMe",
            "MIX_A",
            "LISTN_1048577"
        ]
    );
    assert!(verify_mount(mount.path()).ok);

    // 5. `--prune` deletes KeepMe and OrphanKeep, NEVER touches system playlists (1048577 & PLAYING).
    let pruned = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: true,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap();
    assert!(pruned.backup_dir.is_some());
    assert_eq!(
        pruned
            .pruned
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["KeepMe", "OrphanKeep"]
    );
    assert!(!list_file_path(mount.path(), keep_id).exists());
    assert!(!list_file_path(mount.path(), orphan_id).exists());
    assert!(list_file_path(mount.path(), 1_048_577).exists());
    assert!(list_file_path(mount.path(), 1_048_579).exists());

    let final_report = list_playlists(mount.path()).unwrap();
    let final_sorted: Vec<&str> = final_report
        .playlists
        .iter()
        .filter(|p| !p.orphan)
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        final_sorted,
        vec!["Delta", "Alpha", "Beta", "Zeta", "MIX_A", "LISTN_1048577"]
    );
    assert!(final_report.playlists.iter().any(|p| p.name == "PLAYING"));
    assert!(verify_mount(mount.path()).ok);
}

#[test]
fn sync_rejects_ambiguous_existing_device_names_independent_of_inputs() {
    let mount = setup_synthetic_mount("sync-ambiguous-device");
    let backups = TempDir::new("sync-ambiguous-device-backups");
    let m3u_dir = TempDir::new("sync-ambiguous-device-m3u");

    // Input directory ONLY contains MIX_A.m3u — does NOT mention Twins or CaseDup.
    fs::write(
        m3u_dir.path().join("MIX_A.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    // Device has two duplicate playlists named "Twins" (1048835, 1048836) AND two case-ambiguous
    // playlists ("CaseDup" 1048837, "casedup" 1048838).
    fs::write(
        list_file_path(mount.path(), 1_048_835),
        HeatFile::new_playlist(1_048_835, "Twins".to_owned(), &[1001], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        list_file_path(mount.path(), 1_048_836),
        HeatFile::new_playlist(1_048_836, "Twins".to_owned(), &[1002], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        list_file_path(mount.path(), 1_048_837),
        HeatFile::new_playlist(1_048_837, "CaseDup".to_owned(), &[1001], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        list_file_path(mount.path(), 1_048_838),
        HeatFile::new_playlist(1_048_838, "casedup".to_owned(), &[1003], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        sort_path(mount.path()),
        HeatFile::new_sort(&[
            1_048_835,
            1_048_836,
            1_048_837,
            1_048_838,
            USER_MIN_ID,
            1_048_577,
        ])
        .encode()
        .unwrap(),
    )
    .unwrap();

    let orig_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    // Must fail BEFORE planning updates or deletions across all combinations of prune / dry_run.
    for (prune, dry_run) in [(false, false), (false, true), (true, false), (true, true)] {
        let err = sync_playlists(
            mount.path(),
            m3u_dir.path(),
            &mut SyncOptions {
                prune,
                dry_run,
                no_backup: false,
                force: false,
                backup_root: Some(backups.path()),
                on_backup: None,
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, Error::SyncValidationFailed(_)),
            "expected SyncValidationFailed for prune={prune} dry_run={dry_run}, got {err:?}"
        );
        assert!(msg.contains("Twins"));
        assert!(msg.contains("1048835") && msg.contains("1048836"));
        assert!(msg.contains("CaseDup") && msg.contains("casedup"));
        assert!(msg.contains("1048837") && msg.contains("1048838"));
    }

    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);
    assert!(list_file_path(mount.path(), 1_048_835).exists());
    assert!(list_file_path(mount.path(), 1_048_836).exists());
    assert!(list_file_path(mount.path(), 1_048_837).exists());
    assert!(list_file_path(mount.path(), 1_048_838).exists());
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);
}

#[test]
fn sync_validation_reports_all_errors_and_aborts_with_zero_writes() {
    let mount = setup_synthetic_mount("sync-validate");
    let backups = TempDir::new("sync-validate-backups");
    let m3u_dir = TempDir::new("sync-validate-m3u");

    // Add duplicate existing device playlists both named "Twins".
    fs::write(
        list_file_path(mount.path(), 1_048_835),
        HeatFile::new_playlist(1_048_835, "Twins".to_owned(), &[1001], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        list_file_path(mount.path(), 1_048_836),
        HeatFile::new_playlist(1_048_836, "Twins".to_owned(), &[1002], 0x41)
            .encode()
            .unwrap(),
    )
    .unwrap();
    fs::write(
        sort_path(mount.path()),
        HeatFile::new_sort(&[1_048_835, 1_048_836, USER_MIN_ID, 1_048_577])
            .encode()
            .unwrap(),
    )
    .unwrap();

    let orig_mix = fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap();
    let orig_sort = fs::read(sort_path(mount.path())).unwrap();

    // Empty M3U directory must abort cleanly even with `--prune`.
    let empty_err = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: true,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();
    assert!(matches!(empty_err, Error::InvalidInput(_)));
    assert!(list_file_path(mount.path(), USER_MIN_ID).exists());

    // Populate a directory with multiple distinct validation errors at once:
    // 1. Valid playlist (must NOT be written!)
    fs::write(
        m3u_dir.path().join("GoodOne.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    // 2. Stem collision: Collide.m3u + Collide.m3u8
    fs::write(
        m3u_dir.path().join("Collide.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    fs::write(
        m3u_dir.path().join("Collide.m3u8"),
        "music/Jazz/Sample Quartet/01. Blue Room.flac\n",
    )
    .unwrap();
    // 3. Empty M3U
    fs::write(m3u_dir.path().join("Empty.m3u"), "#EXTM3U\n\n").unwrap();
    // 4. Two separate M3Us with unmatched tracks
    fs::write(m3u_dir.path().join("BadOne.m3u"), "music/missing_a.flac\n").unwrap();
    fs::write(m3u_dir.path().join("BadTwo.m3u"), "music/missing_b.flac\n").unwrap();
    // 5. System playlist collision
    fs::write(
        m3u_dir.path().join("PLAYING.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    // 6. Duplicate existing device playlist names ("Twins")
    fs::write(
        m3u_dir.path().join("Twins.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    // 7. Case-only conflict with existing device playlist ("MIX_A" vs "mix_a.m3u")
    fs::write(
        m3u_dir.path().join("mix_a.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();

    let err = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: true,
            dry_run: false,
            no_backup: false,
            force: false,
            backup_root: Some(backups.path()),
            on_backup: None,
        },
    )
    .unwrap_err();

    let msg = err.to_string();
    match &err {
        Error::SyncValidationFailed(errors) => {
            assert!(
                errors.len() >= 7,
                "expected all validation errors to be reported together, got {}: {errors:#?}",
                errors.len()
            );
        }
        other => panic!("expected SyncValidationFailed, got {other:?}"),
    }
    assert!(msg.contains("Collide.m3u") && msg.contains("Collide.m3u8"));
    assert!(msg.contains("Empty.m3u"));
    assert!(msg.contains("missing_a.flac"));
    assert!(msg.contains("missing_b.flac"));
    assert!(msg.contains("PLAYING"));
    assert!(msg.contains("Twins"));
    assert!(msg.contains("mix_a"));

    // ZERO writes and ZERO backups occurred (GoodOne was NOT created).
    assert_eq!(fs::read_dir(backups.path()).unwrap().count(), 0);
    assert!(!list_file_path(mount.path(), 1_048_858).exists());
    assert_eq!(
        fs::read(list_file_path(mount.path(), USER_MIN_ID)).unwrap(),
        orig_mix
    );
    assert_eq!(fs::read(sort_path(mount.path())).unwrap(), orig_sort);
}

#[test]
fn multibyte_utf8_playlist_names_and_newlylist_files_do_not_panic() {
    let mount = setup_synthetic_mount("utf8-prefix-boundary");
    let m3u_dir = TempDir::new("utf8-prefix-boundary-m3u");

    // Place a multi-byte UTF-8 file in Playlist/Newlylist whose byte offset 7 falls mid-character.
    fs::write(
        mount
            .path()
            .join("Playlist")
            .join("Newlylist")
            .join("示例曲.flac"),
        b"unrelated",
    )
    .unwrap();
    assert_eq!(allocate_next_playlist_id(mount.path()).unwrap(), 1_048_858);

    // Playlist name "AB测试歌单" has byte offset 6 inside '试' (bytes 5..8); exercise set, show, delete, sync.
    let created = set_playlist(
        mount.path(),
        "AB测试歌单",
        &[1001, 1003],
        &mut SetOptions {
            placement: SortPlacement::Top,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("set AB测试歌单 must not panic on UTF-8 boundary");
    assert!(created.created);
    assert_eq!(created.playlist_id, 1_048_858);

    let shown = show_playlist(mount.path(), "AB测试歌单").expect("show AB测试歌单");
    assert_eq!(shown.id, 1_048_858);
    assert_eq!(shown.name, "AB测试歌单");

    let deleted = delete_playlist(
        mount.path(),
        "AB测试歌单",
        &mut DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("delete AB测试歌单");
    assert_eq!(deleted.playlist_id, 1_048_858);

    // Exercise sync with AB测试歌单.m3u as well.
    fs::write(
        m3u_dir.path().join("AB测试歌单.m3u"),
        "music/Electronic/Album One/01. Morning Light.flac\n",
    )
    .unwrap();
    let synced = sync_playlists(
        mount.path(),
        m3u_dir.path(),
        &mut SyncOptions {
            prune: false,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        },
    )
    .expect("sync AB测试歌单.m3u");
    assert_eq!(synced.created.len(), 1);
    assert_eq!(synced.created[0].name, "AB测试歌单");
    assert!(verify_mount(mount.path()).ok);
}

#[cfg(unix)]
#[test]
fn check_json_handles_non_utf8_unix_mount_path_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use ltos_playlist::store::{SyncOutcome, SyncedPlaylist};

    let base = TempDir::new("non-utf8-base");
    let non_utf8_leaf = OsString::from_vec(b"ltos-mount-\xff-test".to_vec());
    let non_utf8_mount = base.path().join(&non_utf8_leaf);

    // On filesystems that allow raw non-UTF-8 directory names (e.g. Linux ext4/tmpfs), test a full
    // healthy synthetic mount; on APFS (which rejects invalid UTF-8 filenames with EILSEQ), test
    // passing the non-UTF-8 mount path through CLI parsing and `check --json` without panicking.
    let created_real_dir = fs::create_dir(&non_utf8_mount).is_ok();
    if created_real_dir {
        populate_synthetic_mount(&non_utf8_mount);
    }

    let cli = Cli::try_parse_from([
        OsString::from("ltos-playlist"),
        OsString::from("--mount"),
        non_utf8_mount.as_os_str().to_os_string(),
        OsString::from("check"),
        OsString::from("--json"),
    ])
    .expect("parse non-UTF-8 --mount path");

    let mut out = Vec::new();
    let res = run(cli, &mut out);
    if created_real_dir {
        assert!(res.is_ok(), "healthy non-UTF-8 mount check failed: {res:?}");
    } else {
        assert!(matches!(res, Err(Error::PreflightFailed { .. })));
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&out).expect("check --json output must be valid JSON");
    assert_eq!(parsed["ok"], created_real_dir);
    let mount_str = parsed["mount"]
        .as_str()
        .expect("mount serialized as string");
    assert!(mount_str.contains("ltos-mount-\u{fffd}-test"));

    // Also verify SyncOutcome JSON serialization never fails on non-UTF-8 paths.
    let outcome = SyncOutcome {
        dry_run: true,
        gen_flag: 0x41,
        created: vec![SyncedPlaylist {
            id: USER_MIN_ID,
            name: "Mix".to_owned(),
            source: non_utf8_mount.join("Mix.m3u"),
            track_count: 1,
        }],
        updated: Vec::new(),
        unchanged: Vec::new(),
        pruned: Vec::new(),
        sort_updated: true,
        backup_dir: Some(non_utf8_mount.clone()),
    };
    let outcome_json =
        serde_json::to_string_pretty(&outcome).expect("SyncOutcome serializes safely");
    assert!(outcome_json.contains("ltos-mount-\u{fffd}-test"));
}

#[test]
#[ignore = "read-only verification against a live LTOS mount specified by LTOS_LIVE_MOUNT"]
fn live_dap_readonly_verification() {
    let Some(raw_mount) = std::env::var_os("LTOS_LIVE_MOUNT").filter(|v| !v.is_empty()) else {
        eprintln!("skipping live_dap_readonly_verification: LTOS_LIVE_MOUNT is not set");
        return;
    };
    let mount = PathBuf::from(raw_mount);
    assert!(
        mount.is_dir(),
        "LTOS_LIVE_MOUNT is not a mounted directory: {}",
        mount.display()
    );

    let preflight = verify_mount(&mount);
    assert!(
        preflight.ok,
        "live mount failed preflight verification: {:?}",
        preflight.issues
    );
    assert!(preflight.memdb.valid);
    assert!(preflight.memdb.track_count > 0);
    assert!(preflight.sort_file.exists);
    assert!(preflight.sort_file.valid);
    assert!(preflight.sort_file.crc_valid);

    let report = list_playlists(&mount).expect("list live playlists");
    assert!(!report.playlists.is_empty());

    for pl in &report.playlists {
        assert!(!pl.missing_file, "missing file for playlist {}", pl.id);
        assert!(
            pl.crc_valid,
            "invalid CRC-32 for playlist {} ({})",
            pl.id, pl.name
        );
        let detail = show_playlist(&mount, &format!("id:{}", pl.id)).expect("show live playlist");
        assert!(detail.crc_valid);
        if !pl.is_system {
            for entry in &detail.tracks {
                assert!(
                    entry.track.is_some(),
                    "unresolved track {} in user playlist {} ({})",
                    entry.track_id,
                    pl.id,
                    pl.name
                );
            }
        }
    }

    // Also verify every Newlylist/NEWLYL_* HEAT checksum read-only.
    let newly_dir = mount.join("Playlist").join("Newlylist");
    if newly_dir.is_dir() {
        for item in fs::read_dir(&newly_dir).unwrap() {
            let item = item.unwrap();
            let name = item.file_name();
            if let Some(s) = name.to_str()
                && s.starts_with("NEWLYL_")
            {
                let bytes = fs::read(item.path()).unwrap();
                let heat = HeatFile::parse(&bytes).expect("parse NEWLYL_*");
                assert!(heat.crc_valid(), "invalid CRC-32 for {s}");
            }
        }
    }
}
