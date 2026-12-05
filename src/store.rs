use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::heat::{
    DEFAULT_GEN_FLAG, ENTRY_TYPE_PLAYLIST, ENTRY_TYPE_TRACK, HeatEntry, HeatFile, RECORD_TYPE_LIST,
    SYSTEM_MAX_ID, is_system_playlist, validate_playlist_name,
};
use crate::m3u::{M3uResolver, resolve_m3u_file};
use crate::memdb::{MemDb, Track};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static PROCESS_VOLUME_LOCKS: OnceLock<ProcessLockTable> = OnceLock::new();

const LOCK_FILE_NAME: &str = ".ltos-playlist.lock";
const TMP_FILE_PREFIX: &str = ".ltos-playlist-tmp-";
const RECOVERY_FILE_PREFIX: &str = ".ltos-recovery-";
const SYSTEM_MODEL_MARKER_SUFFIXES: &[&str] = &["ID", "LHW", "LRV", "LSN", "MAC"];
const KNOWN_SYSTEM_MODEL_MARKERS: &[&str] = &[
    "PAWTOUCH2",
    "PAWTOUCH",
    "PAW6K",
    "PAW5K",
    "PAWGOLD",
    "PAWPICO",
];

struct ProcessLockTable {
    active: Mutex<HashSet<PathBuf>>,
    cv: Condvar,
}

struct InProcessVolumeGuard {
    key: PathBuf,
}

impl InProcessVolumeGuard {
    fn acquire(key: PathBuf) -> Self {
        let table = PROCESS_VOLUME_LOCKS.get_or_init(|| ProcessLockTable {
            active: Mutex::new(HashSet::new()),
            cv: Condvar::new(),
        });
        let mut active = table
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while active.contains(&key) {
            active = table
                .cv
                .wait(active)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        active.insert(key.clone());
        Self { key }
    }
}

impl Drop for InProcessVolumeGuard {
    fn drop(&mut self) {
        if let Some(table) = PROCESS_VOLUME_LOCKS.get() {
            let mut active = table
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.remove(&self.key);
            table.cv.notify_all();
        }
    }
}

struct VolumeWriteLock {
    // Dropped first so the OS lock releases before waking in-process waiters.
    file: File,
    _in_process: InProcessVolumeGuard,
}

impl VolumeWriteLock {
    fn acquire(mount: &Path) -> Result<Self> {
        let dir = playlist_dir(mount);
        if !dir.is_dir() {
            return Err(Error::io(
                &dir,
                io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
            ));
        }
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        let in_process = InProcessVolumeGuard::acquire(canonical.clone());
        let file = acquire_os_volume_lock(&canonical)?;

        Ok(Self {
            file,
            _in_process: in_process,
        })
    }
}

impl Drop for VolumeWriteLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_os_volume_lock(canonical_playlist_dir: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        // Lock the mounted Playlist directory handle directly so all callers share the same
        // OS lock regardless of TMPDIR and without creating files on the DAP.
        let dir_file = File::open(canonical_playlist_dir)
            .map_err(|source| Error::io(canonical_playlist_dir, source))?;
        match dir_file.lock() {
            Ok(()) => return Ok(dir_file),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {}
            Err(err) => return Err(Error::io(canonical_playlist_dir, err)),
        }
    }

    acquire_fallback_host_lock(canonical_playlist_dir)
}

// On platforms without directory locking (e.g. Windows) or filesystems returning Unsupported,
// derive a machine-global host lock path independent of ALL process environment variables
// (HOME, XDG_CACHE_HOME, LOCALAPPDATA, ProgramData, ALLUSERSPROFILE, TMPDIR, TEMP, TMP)
// using LOCK_FILE_NAME (`.ltos-playlist.lock`) inside a per-mount parent directory, so all
// callers for the same mounted Playlist directory serialize without writing to the DAP SD card.
fn acquire_fallback_host_lock(canonical_playlist_dir: &Path) -> Result<File> {
    let lock_path = ensure_fallback_lock_path(canonical_playlist_dir)?;
    let file = open_verified_lock_file(&lock_path)?;
    file.lock()
        .map_err(|source| Error::io(&lock_path, source))?;
    Ok(file)
}

fn ensure_fallback_lock_path(canonical_playlist_dir: &Path) -> Result<PathBuf> {
    let bucket = fallback_lock_bucket_dir(canonical_playlist_dir)?;
    ensure_real_directory(&bucket)?;
    Ok(bucket.join(LOCK_FILE_NAME))
}

fn ensure_real_directory(dir: &Path) -> Result<()> {
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            ) => {}
        Err(source) => return Err(Error::io(dir, source)),
    }
    let meta = fs::symlink_metadata(dir).map_err(|source| Error::io(dir, source))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(Error::io(
            dir,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to use symlink or non-directory as lock parent",
            ),
        ));
    }
    Ok(())
}

fn open_verified_lock_file(lock_path: &Path) -> Result<File> {
    // First attempt atomic exclusive creation (`O_CREAT | O_EXCL` / `CREATE_NEW`), which never
    // follows any existing live or dangling symlink.
    match OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(lock_path)
    {
        Ok(file) => return Ok(file),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            ) => {}
        Err(source) => return Err(Error::io(lock_path, source)),
    }

    // Existing entry: verify it is a regular file (never a symlink, directory, FIFO, or socket)
    // before opening without `create(true)`, then re-verify the opened descriptor matches.
    let before = fs::symlink_metadata(lock_path).map_err(|source| Error::io(lock_path, source))?;
    if before.file_type().is_symlink() || !before.file_type().is_file() {
        return Err(Error::io(
            lock_path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to open symlink or non-regular lock file",
            ),
        ));
    }

    let file = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            // Another local user may already own the shared lock file in sticky /tmp or
            // ProgramData; both Unix flock(2) and Windows LockFileEx support exclusive locks
            // on read-only handles.
            OpenOptions::new()
                .read(true)
                .open(lock_path)
                .map_err(|source| Error::io(lock_path, source))?
        }
        Err(source) => return Err(Error::io(lock_path, source)),
    };

    let fd_meta = file
        .metadata()
        .map_err(|source| Error::io(lock_path, source))?;
    let after = fs::symlink_metadata(lock_path).map_err(|source| Error::io(lock_path, source))?;
    if !fd_meta.is_file() || after.file_type().is_symlink() || !after.file_type().is_file() {
        return Err(Error::io(
            lock_path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to lock symlink or non-regular lock file",
            ),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fd_meta.dev() != before.dev()
            || fd_meta.ino() != before.ino()
            || fd_meta.dev() != after.dev()
            || fd_meta.ino() != after.ino()
        {
            return Err(Error::io(
                lock_path,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "lock file changed identity during open",
                ),
            ));
        }
    }

    Ok(file)
}

fn fallback_lock_bucket_dir(canonical_playlist_dir: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(canonical_playlist_dir)
            .map_err(|source| Error::io(canonical_playlist_dir, source))?;
        let base_candidate = if Path::new("/tmp").is_dir() {
            Path::new("/tmp")
        } else {
            Path::new("/var/tmp")
        };
        let base =
            fs::canonicalize(base_candidate).map_err(|source| Error::io(base_candidate, source))?;
        Ok(base.join(format!(
            "ltos-playlist-lock-u-{:016x}-{:016x}",
            meta.dev(),
            meta.ino()
        )))
    }

    #[cfg(not(unix))]
    {
        let root = ensure_machine_global_lock_root()?;
        let hash = hash_path_case_insensitive_fnv1a128(canonical_playlist_dir);
        Ok(root.join(format!("w-{hash:032x}")))
    }
}

#[cfg(not(unix))]
fn ensure_machine_global_lock_root() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        // Derive the machine-wide ProgramData path from the OS kernel Windows directory
        // (`GetSystemWindowsDirectoryW`) rather than any caller environment variable.
        let system_root = windows_system_drive_root();
        let program_data = system_root.join("ProgramData");
        if !program_data.is_dir() {
            ensure_real_directory(&program_data)?;
        }
        let app_dir = program_data.join("ltos-playlist");
        ensure_real_directory(&app_dir)?;
        let locks_dir = app_dir.join("locks");
        ensure_real_directory(&locks_dir)?;
        Ok(locks_dir)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(PathBuf::from("/tmp"))
    }
}

#[cfg(target_os = "windows")]
fn windows_system_drive_root() -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::Component;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemWindowsDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }

    let mut buf = vec![0u16; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let win_dir = if len == 0 {
        PathBuf::from(r"C:\Windows")
    } else if len < buf.len() {
        PathBuf::from(OsString::from_wide(&buf[..len]))
    } else {
        let mut wide = vec![0u16; len];
        let len2 =
            unsafe { GetSystemWindowsDirectoryW(wide.as_mut_ptr(), wide.len() as u32) } as usize;
        if len2 == 0 || len2 >= wide.len() {
            PathBuf::from(r"C:\Windows")
        } else {
            PathBuf::from(OsString::from_wide(&wide[..len2]))
        }
    };

    let mut root = PathBuf::new();
    for comp in win_dir.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => root.push(comp.as_os_str()),
            _ => break,
        }
    }
    if root.as_os_str().is_empty() {
        PathBuf::from(r"C:\")
    } else {
        root
    }
}

#[cfg(not(unix))]
fn hash_path_case_insensitive_fnv1a128(path: &Path) -> u128 {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u128::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    hash
}

fn serialize_path_lossy<S>(path: &Path, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&path.to_string_lossy())
}

fn serialize_opt_path_lossy<S>(
    path: &Option<PathBuf>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match path {
        Some(p) => serializer.serialize_some(&p.to_string_lossy()),
        None => serializer.serialize_none(),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SortFileInfo {
    pub exists: bool,
    pub valid: bool,
    pub crc_valid: bool,
    pub header_crc_valid: bool,
    pub payload_crc_valid: bool,
    pub count_matches: bool,
    pub entry_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvalidListFileInfo {
    pub file_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistSummary {
    pub id: u32,
    pub name: String,
    pub track_count: usize,
    pub is_system: bool,
    pub orphan: bool,
    pub missing_file: bool,
    pub crc_valid: bool,
    pub header_crc_valid: bool,
    pub payload_crc_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistListReport {
    pub sort_file: SortFileInfo,
    pub playlists: Vec<PlaylistSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub invalid_list_files: Vec<InvalidListFileInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemDbCheckInfo {
    pub exists: bool,
    pub valid: bool,
    pub track_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistCheckSummary {
    pub id: u32,
    pub name: String,
    pub is_system: bool,
    pub orphan: bool,
    pub missing_file: bool,
    pub track_count: usize,
    pub crc_valid: bool,
    pub header_crc_valid: bool,
    pub payload_crc_valid: bool,
    pub count_matches: bool,
    pub record_type_valid: bool,
    pub id_matches: bool,
    pub unresolved_track_ids: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreflightReport {
    pub ok: bool,
    #[serde(serialize_with = "serialize_path_lossy")]
    pub mount: PathBuf,
    pub detected_models: Vec<String>,
    pub memdb: MemDbCheckInfo,
    pub sort_file: SortFileInfo,
    pub playlists: Vec<PlaylistCheckSummary>,
    pub invalid_list_files: Vec<InvalidListFileInfo>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowTrackEntry {
    pub index: usize,
    pub track_id: u32,
    pub entry_type: u16,
    pub flag: u16,
    pub track: Option<Track>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistDetail {
    pub id: u32,
    pub name: String,
    pub is_system: bool,
    pub orphan: bool,
    pub track_count: usize,
    pub crc_valid: bool,
    pub header_crc_valid: bool,
    pub payload_crc_valid: bool,
    pub tracks: Vec<ShowTrackEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortPlacement {
    KeepOrTop,
    Top,
    Bottom,
}

pub type BackupCallback<'a> = &'a mut dyn FnMut(&Path) -> Result<()>;

pub struct SetOptions<'a> {
    pub placement: SortPlacement,
    pub dry_run: bool,
    pub no_backup: bool,
    pub force: bool,
    pub backup_root: Option<&'a Path>,
    pub on_backup: Option<BackupCallback<'a>>,
}

#[derive(Debug, Clone)]
pub struct SetOutcome {
    pub created: bool,
    pub dry_run: bool,
    pub playlist_id: u32,
    pub name: String,
    pub track_count: usize,
    pub gen_flag: u16,
    pub sort_index: usize,
    pub backup_dir: Option<PathBuf>,
}

pub struct DeleteOptions<'a> {
    pub dry_run: bool,
    pub no_backup: bool,
    pub force: bool,
    pub backup_root: Option<&'a Path>,
    pub on_backup: Option<BackupCallback<'a>>,
}

#[derive(Debug, Clone)]
pub struct DeleteOutcome {
    pub dry_run: bool,
    pub playlist_id: u32,
    pub name: String,
    pub removed_from_sort: bool,
    pub backup_dir: Option<PathBuf>,
}

pub struct SyncOptions<'a> {
    pub prune: bool,
    pub dry_run: bool,
    pub no_backup: bool,
    pub force: bool,
    pub backup_root: Option<&'a Path>,
    pub on_backup: Option<BackupCallback<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncedPlaylist {
    pub id: u32,
    pub name: String,
    #[serde(serialize_with = "serialize_path_lossy")]
    pub source: PathBuf,
    pub track_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrunedPlaylist {
    pub id: u32,
    pub name: String,
    pub removed_from_sort: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncOutcome {
    pub dry_run: bool,
    pub gen_flag: u16,
    pub created: Vec<SyncedPlaylist>,
    pub updated: Vec<SyncedPlaylist>,
    pub unchanged: Vec<SyncedPlaylist>,
    pub pruned: Vec<PrunedPlaylist>,
    pub sort_updated: bool,
    #[serde(serialize_with = "serialize_opt_path_lossy")]
    pub backup_dir: Option<PathBuf>,
}

enum SetTrackSource<'a> {
    Ids(&'a [u32]),
    M3uFile(&'a Path),
}

#[derive(Debug)]
struct LoadedListEntry {
    id: u32,
    parsed: Result<HeatFile>,
}

#[derive(Debug)]
struct InvalidListFile {
    file_name: String,
    parsed_id: Option<u32>,
    reason: String,
}

impl InvalidListFile {
    fn to_info(&self) -> InvalidListFileInfo {
        InvalidListFileInfo {
            file_name: self.file_name.clone(),
            reason: self.reason.clone(),
        }
    }
}

#[derive(Debug)]
struct ScannedListDir {
    canonical: BTreeMap<u32, LoadedListEntry>,
    invalid_files: Vec<InvalidListFile>,
}

#[derive(Debug, Clone)]
struct ParsedM3uSpec {
    name: String,
    source: PathBuf,
    track_ids: Vec<u32>,
}

trait PublishOps {
    fn stage(&self, target: &Path, bytes: &[u8]) -> io::Result<PathBuf>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
}

struct RealPublishOps;

impl PublishOps for RealPublishOps {
    fn stage(&self, target: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
        let tmp_path = temp_sibling_path(target, "stage")?;
        let write_res = (|| -> io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(tmp_path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }
}

pub fn playlist_dir(mount: &Path) -> PathBuf {
    mount.join("Playlist")
}

pub fn newlylist_dir(mount: &Path) -> PathBuf {
    playlist_dir(mount).join("Newlylist")
}

pub fn sort_path(mount: &Path) -> PathBuf {
    playlist_dir(mount).join("PlayListN_Sort")
}

pub fn list_file_path(mount: &Path, id: u32) -> PathBuf {
    playlist_dir(mount).join(format!("LISTN_{id}"))
}

pub fn memdb_path(mount: &Path) -> PathBuf {
    mount.join("MEDIA_SYSTEM").join("MemDB")
}

pub fn system_data_path(mount: &Path) -> PathBuf {
    mount.join("MEDIA_SYSTEM").join("System_Data")
}

pub fn load_memdb(mount: &Path) -> Result<MemDb> {
    MemDb::load(&memdb_path(mount))
}

pub fn is_ltos_mount(path: &Path) -> bool {
    memdb_path(path).is_file() && sort_path(path).is_file()
}

pub fn detect_ltos_mounts_in(scan_root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(scan_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::io(scan_root, err)),
    };

    let mut matches = Vec::new();
    for item in entries.flatten() {
        let candidate = item.path();
        if is_ltos_mount(&candidate) {
            matches.push(candidate);
        }
    }
    matches.sort();
    Ok(matches)
}

pub fn resolve_mount(explicit: Option<&Path>) -> Result<PathBuf> {
    resolve_mount_with_scan_root(explicit, default_mount_scan_root())
}

pub fn resolve_mount_with_scan_root(
    explicit: Option<&Path>,
    scan_root: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.as_os_str().is_empty() {
            return Err(Error::MountResolution(
                "mount path cannot be empty; pass --mount <PATH> or set LTOS_MOUNT".to_owned(),
            ));
        }
        return Ok(path.to_path_buf());
    }

    let Some(root) = scan_root else {
        return Err(Error::MountResolution(
            "automatic LTOS volume detection is only supported on macOS; pass --mount <PATH> or set LTOS_MOUNT"
                .to_owned(),
        ));
    };

    let matches = detect_ltos_mounts_in(root)?;
    match matches.as_slice() {
        [] => Err(Error::MountResolution(format!(
            "no Lotoo LTOS volume found under {} (expected both MEDIA_SYSTEM/MemDB and Playlist/PlayListN_Sort); pass --mount <PATH> or set LTOS_MOUNT",
            root.display()
        ))),
        [single] => Ok(single.clone()),
        many => {
            let rendered = many
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(Error::MountResolution(format!(
                "multiple Lotoo LTOS volumes found under {}: {rendered}; pass --mount <PATH> or set LTOS_MOUNT to choose one",
                root.display()
            )))
        }
    }
}

fn default_mount_scan_root() -> Option<&'static Path> {
    #[cfg(target_os = "macos")]
    {
        Some(Path::new("/Volumes"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Detects known non-sensitive Lotoo model marker prefixes from `SYSTEM/` filenames only.
/// Never opens or reads any file under `SYSTEM/` (in particular `*-ID`, `*-LSN`, `*-MAC`),
/// and emits only allowlisted static model names.
pub fn detect_system_model_markers(mount: &Path) -> Vec<String> {
    let sys_dir = mount.join("SYSTEM");
    let Ok(entries) = fs::read_dir(&sys_dir) else {
        return Vec::new();
    };
    let mut models = BTreeSet::new();
    for item in entries.flatten() {
        let fname = item.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Some((prefix, suffix)) = name.rsplit_once('-') else {
            continue;
        };
        if !SYSTEM_MODEL_MARKER_SUFFIXES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(suffix))
        {
            continue;
        }
        if let Some(&known) = KNOWN_SYSTEM_MODEL_MARKERS
            .iter()
            .find(|m| m.eq_ignore_ascii_case(prefix))
        {
            models.insert(known.to_owned());
        }
    }
    models.into_iter().collect()
}

pub fn verify_mount(mount: &Path) -> PreflightReport {
    verify_mount_and_load(mount).0
}

fn require_preflight_under_lock(mount: &Path) -> Result<(MemDb, ScannedListDir)> {
    let (report, loaded_db, scanned) = verify_mount_and_load(mount);
    if !report.ok {
        return Err(Error::PreflightFailed {
            report: Box::new(report),
            write_aborted: true,
        });
    }
    let db = loaded_db.ok_or_else(|| {
        Error::InvalidMemDb("MemDB was not loaded during preflight verification".to_owned())
    })?;
    let scanned = scanned.ok_or_else(|| {
        Error::io(
            playlist_dir(mount),
            io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
        )
    })?;
    Ok((db, scanned))
}

fn verify_mount_and_load(mount: &Path) -> (PreflightReport, Option<MemDb>, Option<ScannedListDir>) {
    let detected_models = detect_system_model_markers(mount);
    let mut issues = Vec::new();

    let path = memdb_path(mount);
    let (memdb_info, owned_db) = match fs::read(&path) {
        Ok(bytes) => match MemDb::parse(&bytes) {
            Ok(db) => (
                MemDbCheckInfo {
                    exists: true,
                    valid: true,
                    track_count: db.len(),
                    error: None,
                },
                Some(db),
            ),
            Err(err) => {
                let msg = err.to_string();
                issues.push(format!("MEDIA_SYSTEM/MemDB invalid: {msg}"));
                (
                    MemDbCheckInfo {
                        exists: true,
                        valid: false,
                        track_count: 0,
                        error: Some(msg),
                    },
                    None,
                )
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let msg = format!("{} not found", path.display());
            issues.push(format!("MEDIA_SYSTEM/MemDB missing: {msg}"));
            (
                MemDbCheckInfo {
                    exists: false,
                    valid: false,
                    track_count: 0,
                    error: Some(msg),
                },
                None,
            )
        }
        Err(err) => {
            let msg = format!("{}: {err}", path.display());
            issues.push(format!("MEDIA_SYSTEM/MemDB unreadable: {msg}"));
            (
                MemDbCheckInfo {
                    exists: true,
                    valid: false,
                    track_count: 0,
                    error: Some(msg),
                },
                None,
            )
        }
    };
    let db_ref = owned_db.as_ref();

    let pdir = playlist_dir(mount);
    if !pdir.is_dir() {
        let msg = format!("Playlist directory does not exist: {}", pdir.display());
        issues.push(msg.clone());
        let report = PreflightReport {
            ok: false,
            mount: mount.to_path_buf(),
            detected_models,
            memdb: memdb_info,
            sort_file: SortFileInfo {
                exists: false,
                valid: false,
                crc_valid: false,
                header_crc_valid: false,
                payload_crc_valid: false,
                count_matches: false,
                entry_count: 0,
                error: Some(msg),
            },
            playlists: Vec::new(),
            invalid_list_files: Vec::new(),
            issues,
        };
        return (report, owned_db, None);
    }

    let (sort_info, sort_ids) = match read_raw_sort_file(mount) {
        Ok(Some(sort)) => {
            let crc_ok = sort.crc_valid();
            let struct_res = sort.validate_as_sort();
            let valid = crc_ok && struct_res.is_ok();
            let mut sort_errs = Vec::new();
            if let Err(err) = &struct_res {
                let msg = err.to_string();
                issues.push(format!("PlayListN_Sort structure invalid: {msg}"));
                sort_errs.push(msg);
            }
            if !crc_ok {
                let msg = format_crc_failure(&sort);
                issues.push(format!("PlayListN_Sort {msg}"));
                sort_errs.push(msg);
            }
            let ids = if struct_res.is_ok() {
                sort.entries.iter().map(|e| e.id).collect()
            } else {
                Vec::new()
            };
            let info = SortFileInfo {
                exists: true,
                valid,
                crc_valid: crc_ok,
                header_crc_valid: sort.header_crc_valid,
                payload_crc_valid: sort.payload_crc_valid,
                count_matches: sort.count_matches,
                entry_count: sort.entries.len(),
                error: (!sort_errs.is_empty()).then(|| sort_errs.join("; ")),
            };
            (info, ids)
        }
        Ok(None) => {
            let msg = "PlayListN_Sort not found".to_owned();
            issues.push(msg.clone());
            (
                SortFileInfo {
                    exists: false,
                    valid: false,
                    crc_valid: false,
                    header_crc_valid: false,
                    payload_crc_valid: false,
                    count_matches: false,
                    entry_count: 0,
                    error: Some(msg),
                },
                Vec::new(),
            )
        }
        Err(err) => {
            let msg = err.to_string();
            issues.push(format!("PlayListN_Sort invalid: {msg}"));
            (
                SortFileInfo {
                    exists: true,
                    valid: false,
                    crc_valid: false,
                    header_crc_valid: false,
                    payload_crc_valid: false,
                    count_matches: false,
                    entry_count: 0,
                    error: Some(msg),
                },
                Vec::new(),
            )
        }
    };

    let scanned = match scan_list_files(mount) {
        Ok(files) => files,
        Err(err) => {
            issues.push(format!("failed to scan Playlist directory: {err}"));
            let report = PreflightReport {
                ok: false,
                mount: mount.to_path_buf(),
                detected_models,
                memdb: memdb_info,
                sort_file: sort_info,
                playlists: Vec::new(),
                invalid_list_files: Vec::new(),
                issues,
            };
            return (report, owned_db, None);
        }
    };

    let mut invalid_list_files = Vec::with_capacity(scanned.invalid_files.len());
    for inv in &scanned.invalid_files {
        issues.push(format!("Playlist/{}: {}", inv.file_name, inv.reason));
        invalid_list_files.push(inv.to_info());
    }

    let mut playlists = Vec::new();
    let mut seen = HashSet::new();

    for id in sort_ids {
        if !seen.insert(id) {
            continue;
        }
        match scanned.canonical.get(&id) {
            Some(entry) => playlists.push(check_loaded_entry(entry, false, db_ref, &mut issues)),
            None => {
                let msg = format!("PlayListN_Sort references missing file Playlist/LISTN_{id}");
                issues.push(msg.clone());
                playlists.push(PlaylistCheckSummary {
                    id,
                    name: format!("LISTN_{id}"),
                    is_system: is_system_playlist(id),
                    orphan: false,
                    missing_file: true,
                    track_count: 0,
                    crc_valid: false,
                    header_crc_valid: false,
                    payload_crc_valid: false,
                    count_matches: false,
                    record_type_valid: false,
                    id_matches: false,
                    unresolved_track_ids: Vec::new(),
                    error: Some(msg),
                });
            }
        }
    }

    for entry in scanned.canonical.values() {
        if !seen.contains(&entry.id) {
            playlists.push(check_loaded_entry(entry, true, db_ref, &mut issues));
        }
    }

    let ok = issues.is_empty();
    let report = PreflightReport {
        ok,
        mount: mount.to_path_buf(),
        detected_models,
        memdb: memdb_info,
        sort_file: sort_info,
        playlists,
        invalid_list_files,
        issues,
    };
    (report, owned_db, Some(scanned))
}

fn check_loaded_entry(
    entry: &LoadedListEntry,
    orphan: bool,
    db: Option<&MemDb>,
    issues: &mut Vec<String>,
) -> PlaylistCheckSummary {
    let is_system = is_system_playlist(entry.id);
    match &entry.parsed {
        Ok(heat) => {
            let id_matches = heat.playlist_id == entry.id;
            let record_type_valid = heat.record_type == RECORD_TYPE_LIST;
            let crc_valid = heat.crc_valid();
            let mut item_errors = Vec::new();

            if !crc_valid {
                let msg = format_crc_failure(heat);
                issues.push(format!(
                    "Playlist/LISTN_{} ({:?}): {msg}",
                    entry.id, heat.name
                ));
                item_errors.push(msg);
            }
            if !id_matches {
                let msg = format!(
                    "header playlist_id {} does not match filename LISTN_{}",
                    heat.playlist_id, entry.id
                );
                issues.push(format!(
                    "Playlist/LISTN_{} ({:?}): {msg}",
                    entry.id, heat.name
                ));
                item_errors.push(msg);
            }
            if !record_type_valid {
                let msg = format!(
                    "unexpected record_type {} (expected {RECORD_TYPE_LIST})",
                    heat.record_type
                );
                issues.push(format!(
                    "Playlist/LISTN_{} ({:?}): {msg}",
                    entry.id, heat.name
                ));
                item_errors.push(msg);
            }

            let mut unresolved_track_ids = Vec::new();
            if !is_system {
                let mut bad_entry_types = BTreeSet::new();
                let mut seen_unresolved = HashSet::new();
                for track_entry in &heat.entries {
                    if track_entry.entry_type != ENTRY_TYPE_TRACK {
                        bad_entry_types.insert(track_entry.entry_type);
                    }
                    if let Some(db) = db
                        && db.get(track_entry.id).is_none()
                        && seen_unresolved.insert(track_entry.id)
                    {
                        unresolved_track_ids.push(track_entry.id);
                    }
                }
                if !bad_entry_types.is_empty() {
                    let rendered = bad_entry_types
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let msg = format!(
                        "unexpected track entry_type(s) [{rendered}] (expected {ENTRY_TYPE_TRACK})"
                    );
                    issues.push(format!(
                        "Playlist/LISTN_{} ({:?}): {msg}",
                        entry.id, heat.name
                    ));
                    item_errors.push(msg);
                }
                if !unresolved_track_ids.is_empty() {
                    let msg = format!(
                        "{} unresolved track ID(s) not found in MemDB: {}",
                        unresolved_track_ids.len(),
                        format_u32_list(&unresolved_track_ids)
                    );
                    issues.push(format!(
                        "Playlist/LISTN_{} ({:?}): {msg}",
                        entry.id, heat.name
                    ));
                    item_errors.push(msg);
                }
            }

            PlaylistCheckSummary {
                id: entry.id,
                name: heat.name.clone(),
                is_system,
                orphan,
                missing_file: false,
                track_count: heat.entries.len(),
                crc_valid,
                header_crc_valid: heat.header_crc_valid,
                payload_crc_valid: heat.payload_crc_valid,
                count_matches: heat.count_matches,
                record_type_valid,
                id_matches,
                unresolved_track_ids,
                error: (!item_errors.is_empty()).then(|| item_errors.join("; ")),
            }
        }
        Err(err) => {
            let msg = err.to_string();
            issues.push(format!("Playlist/LISTN_{}: {msg}", entry.id));
            PlaylistCheckSummary {
                id: entry.id,
                name: format!("LISTN_{}", entry.id),
                is_system,
                orphan,
                missing_file: false,
                track_count: 0,
                crc_valid: false,
                header_crc_valid: false,
                payload_crc_valid: false,
                count_matches: false,
                record_type_valid: false,
                id_matches: false,
                unresolved_track_ids: Vec::new(),
                error: Some(msg),
            }
        }
    }
}

fn format_crc_failure(heat: &HeatFile) -> String {
    let mut parts = Vec::new();
    if !heat.header_crc_valid {
        parts.push("header CRC-32 mismatch");
    }
    if !heat.payload_crc_valid {
        parts.push("payload CRC-32 mismatch");
    }
    if !heat.count_matches {
        parts.push("header/payload count mismatch");
    }
    if parts.is_empty() {
        "invalid HEAT CRC-32".to_owned()
    } else {
        format!("invalid HEAT checksum ({})", parts.join(", "))
    }
}

fn format_u32_list(ids: &[u32]) -> String {
    ids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn list_playlists(mount: &Path) -> Result<PlaylistListReport> {
    let sort_result = read_raw_sort_file(mount);
    let scanned = scan_list_files(mount)?;

    let (sort_info, sort_ids) = match sort_result {
        Ok(Some(sort)) => {
            let crc_ok = sort.crc_valid();
            let struct_res = sort.validate_as_sort();
            let valid = crc_ok && struct_res.is_ok();
            let error = match &struct_res {
                Err(err) => Some(err.to_string()),
                Ok(()) if !crc_ok => Some("PlayListN_Sort has an invalid CRC-32".to_owned()),
                Ok(()) => None,
            };
            // Only treat entries as playlist IDs when the sort container structure itself is valid.
            let ids = if struct_res.is_ok() {
                sort.entries.iter().map(|e| e.id).collect()
            } else {
                Vec::new()
            };
            let info = SortFileInfo {
                exists: true,
                valid,
                crc_valid: crc_ok,
                header_crc_valid: sort.header_crc_valid,
                payload_crc_valid: sort.payload_crc_valid,
                count_matches: sort.count_matches,
                entry_count: sort.entries.len(),
                error,
            };
            (info, ids)
        }
        Ok(None) => (
            SortFileInfo {
                exists: false,
                valid: false,
                crc_valid: false,
                header_crc_valid: false,
                payload_crc_valid: false,
                count_matches: false,
                entry_count: 0,
                error: Some("PlayListN_Sort not found".to_owned()),
            },
            Vec::new(),
        ),
        Err(err) => (
            SortFileInfo {
                exists: true,
                valid: false,
                crc_valid: false,
                header_crc_valid: false,
                payload_crc_valid: false,
                count_matches: false,
                entry_count: 0,
                error: Some(err.to_string()),
            },
            Vec::new(),
        ),
    };

    let mut playlists = Vec::new();
    let mut seen = HashSet::new();

    for id in sort_ids {
        if !seen.insert(id) {
            continue;
        }
        match scanned.canonical.get(&id) {
            Some(entry) => playlists.push(summarize_loaded_entry(entry, false)),
            None => playlists.push(PlaylistSummary {
                id,
                name: format!("LISTN_{id}"),
                track_count: 0,
                is_system: is_system_playlist(id),
                orphan: false,
                missing_file: true,
                crc_valid: false,
                header_crc_valid: false,
                payload_crc_valid: false,
                error: Some(format!("missing file Playlist/LISTN_{id}")),
            }),
        }
    }

    for entry in scanned.canonical.values() {
        if !seen.contains(&entry.id) {
            playlists.push(summarize_loaded_entry(entry, true));
        }
    }

    let invalid_list_files = scanned
        .invalid_files
        .iter()
        .map(InvalidListFile::to_info)
        .collect();

    Ok(PlaylistListReport {
        sort_file: sort_info,
        playlists,
        invalid_list_files,
    })
}

pub fn show_playlist(mount: &Path, query: &str) -> Result<PlaylistDetail> {
    let scanned = scan_list_files(mount)?;
    let sort_ids: HashSet<u32> = match read_raw_sort_file(mount) {
        Ok(Some(sort)) if sort.validate_as_sort().is_ok() => {
            sort.entries.iter().map(|e| e.id).collect()
        }
        _ => HashSet::new(),
    };

    let (id, heat) = resolve_playlist(&scanned.canonical, query)?;
    let db = load_memdb(mount)?;

    let tracks = heat
        .entries
        .iter()
        .enumerate()
        .map(|(i, entry)| ShowTrackEntry {
            index: i + 1,
            track_id: entry.id,
            entry_type: entry.entry_type,
            flag: entry.flag,
            track: db.get(entry.id).cloned(),
        })
        .collect();

    let id_matches = heat.playlist_id == id;
    Ok(PlaylistDetail {
        id,
        name: heat.name.clone(),
        is_system: is_system_playlist(id),
        orphan: !sort_ids.contains(&id),
        track_count: heat.entries.len(),
        crc_valid: heat.crc_valid() && id_matches,
        header_crc_valid: heat.header_crc_valid,
        payload_crc_valid: heat.payload_crc_valid,
        tracks,
    })
}

pub fn set_playlist(
    mount: &Path,
    name: &str,
    track_ids: &[u32],
    opts: &mut SetOptions<'_>,
) -> Result<SetOutcome> {
    set_playlist_with_ops(
        mount,
        name,
        SetTrackSource::Ids(track_ids),
        opts,
        &RealPublishOps,
    )
}

pub fn set_playlist_from_m3u(
    mount: &Path,
    name: &str,
    m3u_path: &Path,
    opts: &mut SetOptions<'_>,
) -> Result<SetOutcome> {
    set_playlist_with_ops(
        mount,
        name,
        SetTrackSource::M3uFile(m3u_path),
        opts,
        &RealPublishOps,
    )
}

fn set_playlist_with_ops(
    mount: &Path,
    name: &str,
    source: SetTrackSource<'_>,
    opts: &mut SetOptions<'_>,
    ops: &dyn PublishOps,
) -> Result<SetOutcome> {
    validate_playlist_name(name)?;

    if let SetTrackSource::Ids(ids) = source
        && ids.is_empty()
    {
        return Err(Error::InvalidInput(
            "playlist requires at least one track ID".to_owned(),
        ));
    }

    if !playlist_dir(mount).is_dir() {
        if !opts.force {
            let report = verify_mount(mount);
            return Err(Error::PreflightFailed {
                report: Box::new(report),
                write_aborted: true,
            });
        }
        return Err(Error::io(
            playlist_dir(mount),
            io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
        ));
    }

    // Acquire the mount lock BEFORE reading MemDB or running preflight so concurrent writers
    // never observe a half-parked playlist or resolve against a stale MemDB snapshot.
    let _write_lock = VolumeWriteLock::acquire(mount)?;

    let (db, scanned) = if !opts.force {
        require_preflight_under_lock(mount)?
    } else {
        let db = load_memdb(mount)?;
        let scanned = scan_list_files(mount)?;
        (db, scanned)
    };

    let track_ids: Vec<u32> = match source {
        SetTrackSource::Ids(ids) => {
            let missing: Vec<u32> = ids
                .iter()
                .copied()
                .filter(|id| db.get(*id).is_none())
                .collect();
            if !missing.is_empty() {
                return Err(Error::MissingTracks(missing));
            }
            ids.to_vec()
        }
        SetTrackSource::M3uFile(m3u_path) => resolve_m3u_file(m3u_path, mount, &db)?,
    };

    let list_files = &scanned.canonical;
    let mut exact_matches: Vec<(u32, &HeatFile)> = Vec::new();
    for entry in list_files.values() {
        if let Ok(heat) = &entry.parsed
            && heat.name == name
        {
            exact_matches.push((entry.id, heat));
        }
    }

    let (playlist_id, created) = match exact_matches.as_slice() {
        [(id, heat)] => {
            if is_system_playlist(*id) || is_system_playlist(heat.playlist_id) {
                return Err(Error::SystemPlaylistRefused {
                    id: *id,
                    name: heat.name.clone(),
                });
            }
            ensure_no_invalid_id_collision(&scanned, *id)?;
            (*id, false)
        }
        [] => {
            if let Some(sys_id) = parse_listn_prefix_id(name)
                && is_system_playlist(sys_id)
            {
                return Err(Error::SystemPlaylistRefused {
                    id: sys_id,
                    name: name.to_owned(),
                });
            }
            let name_lower = name.to_lowercase();
            for entry in list_files.values() {
                if let Ok(heat) = &entry.parsed
                    && (is_system_playlist(entry.id) || is_system_playlist(heat.playlist_id))
                    && heat.name.to_lowercase() == name_lower
                {
                    return Err(Error::SystemPlaylistRefused {
                        id: entry.id,
                        name: heat.name.clone(),
                    });
                }
            }
            let next_id = allocate_next_playlist_id_with_lists(mount, &scanned)?;
            ensure_no_invalid_id_collision(&scanned, next_id)?;
            let target_list = list_file_path(mount, next_id);
            if target_list.exists() {
                return Err(Error::InvalidHeat(format!(
                    "refusing to overwrite unexpected existing file at {}",
                    target_list.display()
                )));
            }
            (next_id, true)
        }
        many => {
            return Err(Error::DuplicatePlaylistName {
                name: name.to_owned(),
                ids: many.iter().map(|(id, _)| *id).collect(),
            });
        }
    };

    let mut sort_heat = match read_valid_sort_file(mount)? {
        Some(sort) => sort,
        None => HeatFile::new_sort(&[]),
    };

    let gen_flag = resolve_gen_flag(mount, list_files);
    let playlist_heat = HeatFile::new_playlist(playlist_id, name.to_owned(), &track_ids, gen_flag);
    let playlist_bytes = playlist_heat.encode()?;

    let sort_index =
        apply_sort_placement(&mut sort_heat.entries, playlist_id, created, opts.placement);
    let sort_bytes = sort_heat.encode()?;

    if opts.dry_run {
        return Ok(SetOutcome {
            created,
            dry_run: true,
            playlist_id,
            name: name.to_owned(),
            track_count: track_ids.len(),
            gen_flag,
            sort_index,
            backup_dir: None,
        });
    }

    let backup_dir = if opts.no_backup {
        None
    } else {
        let dir = backup_playlist_dir(mount, opts.backup_root)?;
        if let Some(cb) = opts.on_backup.as_deref_mut() {
            cb(&dir)?;
        }
        Some(dir)
    };

    let target_list = list_file_path(mount, playlist_id);
    let target_sort = sort_path(mount);
    publish_set_files(
        ops,
        &target_list,
        &playlist_bytes,
        !created,
        &target_sort,
        &sort_bytes,
    )?;
    finalize_playlist_dir(&playlist_dir(mount));

    Ok(SetOutcome {
        created,
        dry_run: false,
        playlist_id,
        name: name.to_owned(),
        track_count: track_ids.len(),
        gen_flag,
        sort_index,
        backup_dir,
    })
}

pub fn delete_playlist(
    mount: &Path,
    query: &str,
    opts: &mut DeleteOptions<'_>,
) -> Result<DeleteOutcome> {
    delete_playlist_with_ops(mount, query, opts, &RealPublishOps)
}

fn delete_playlist_with_ops(
    mount: &Path,
    query: &str,
    opts: &mut DeleteOptions<'_>,
    ops: &dyn PublishOps,
) -> Result<DeleteOutcome> {
    if !playlist_dir(mount).is_dir() {
        if !opts.force {
            let report = verify_mount(mount);
            return Err(Error::PreflightFailed {
                report: Box::new(report),
                write_aborted: true,
            });
        }
        return Err(Error::io(
            playlist_dir(mount),
            io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
        ));
    }

    let _write_lock = VolumeWriteLock::acquire(mount)?;

    let scanned = if !opts.force {
        let (_db, scanned) = require_preflight_under_lock(mount)?;
        scanned
    } else {
        scan_list_files(mount)?
    };
    let list_files = &scanned.canonical;

    let (playlist_id, header_playlist_id, name) = match resolve_playlist(list_files, query) {
        Ok((id, heat)) => (id, heat.playlist_id, heat.name.clone()),
        Err(Error::InvalidHeat(err)) if opts.force => {
            if let Some(id) = parse_explicit_or_plain_id(query)
                && list_files.contains_key(&id)
            {
                if is_system_playlist(id) {
                    return Err(Error::SystemPlaylistRefused {
                        id,
                        name: query.to_owned(),
                    });
                }
                (id, id, format!("LISTN_{id}"))
            } else {
                return Err(Error::InvalidHeat(err));
            }
        }
        Err(Error::PlaylistNotFound(_)) => {
            if let Some(sys_id) = parse_explicit_or_plain_id(query)
                && is_system_playlist(sys_id)
            {
                return Err(Error::SystemPlaylistRefused {
                    id: sys_id,
                    name: query.to_owned(),
                });
            }
            return Err(Error::PlaylistNotFound(query.to_owned()));
        }
        Err(err) => return Err(err),
    };

    if is_system_playlist(playlist_id) || is_system_playlist(header_playlist_id) {
        return Err(Error::SystemPlaylistRefused {
            id: playlist_id,
            name,
        });
    }
    ensure_no_invalid_id_collision(&scanned, playlist_id)?;

    let updated_sort = match read_valid_sort_file(mount)? {
        Some(mut sort) => {
            let before = sort.entries.len();
            sort.entries.retain(|e| e.id != playlist_id);
            let removed = sort.entries.len() != before;
            let bytes = sort.encode()?;
            Some((bytes, removed))
        }
        None => None,
    };

    let removed_from_sort = updated_sort.as_ref().is_some_and(|(_, removed)| *removed);

    if opts.dry_run {
        return Ok(DeleteOutcome {
            dry_run: true,
            playlist_id,
            name,
            removed_from_sort,
            backup_dir: None,
        });
    }

    let backup_dir = if opts.no_backup {
        None
    } else {
        let dir = backup_playlist_dir(mount, opts.backup_root)?;
        if let Some(cb) = opts.on_backup.as_deref_mut() {
            cb(&dir)?;
        }
        Some(dir)
    };

    let target_list = list_file_path(mount, playlist_id);
    let target_sort = sort_path(mount);
    let sort_update = match &updated_sort {
        Some((bytes, true)) => Some((target_sort.as_path(), bytes.as_slice())),
        _ => None,
    };
    publish_delete_files(ops, &target_list, sort_update)?;
    finalize_playlist_dir(&playlist_dir(mount));

    Ok(DeleteOutcome {
        dry_run: false,
        playlist_id,
        name,
        removed_from_sort,
        backup_dir,
    })
}

pub fn sync_playlists(
    mount: &Path,
    m3u_dir: &Path,
    opts: &mut SyncOptions<'_>,
) -> Result<SyncOutcome> {
    sync_playlists_with_ops(mount, m3u_dir, opts, &RealPublishOps)
}

fn sync_playlists_with_ops(
    mount: &Path,
    m3u_dir: &Path,
    opts: &mut SyncOptions<'_>,
    ops: &dyn PublishOps,
) -> Result<SyncOutcome> {
    let m3u_files = scan_m3u_dir(m3u_dir)?;
    if m3u_files.is_empty() {
        return Err(Error::InvalidInput(format!(
            "no .m3u or .m3u8 files found in {}",
            m3u_dir.display()
        )));
    }

    if !playlist_dir(mount).is_dir() {
        if !opts.force {
            let report = verify_mount(mount);
            return Err(Error::PreflightFailed {
                report: Box::new(report),
                write_aborted: true,
            });
        }
        return Err(Error::io(
            playlist_dir(mount),
            io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
        ));
    }

    // Acquire the mount lock BEFORE reading MemDB, running preflight, or resolving M3U files so
    // the entire read-validate-plan-publish cycle sees one consistent on-device snapshot.
    let _write_lock = VolumeWriteLock::acquire(mount)?;

    let (db, scanned) = if !opts.force {
        require_preflight_under_lock(mount)?
    } else {
        let db = load_memdb(mount)?;
        let scanned = scan_list_files(mount)?;
        (db, scanned)
    };

    // Parse and resolve every .m3u/.m3u8 up front against the live MemDB, collecting all errors.
    let (specs, mut validation_errors) = parse_and_resolve_m3u_files(&m3u_files, mount, &db);
    validate_sync_specs_against_device(&specs, &scanned, opts.prune, &mut validation_errors);
    if !validation_errors.is_empty() {
        return Err(Error::SyncValidationFailed(validation_errors));
    }

    let list_files = &scanned.canonical;
    let existing_sort_bytes = fs::read(sort_path(mount)).ok();
    let existing_sort = read_valid_sort_file(mount)?;
    let sort_exists = existing_sort.is_some();
    let existing_sort_entries = existing_sort.map(|s| s.entries).unwrap_or_default();

    let gen_flag = resolve_gen_flag(mount, list_files);
    let mut next_id = allocate_next_playlist_id_with_lists(mount, &scanned)?;

    // Map existing user playlist names to their unique ID (uniqueness was validated above).
    let mut existing_user_by_name: BTreeMap<&str, u32> = BTreeMap::new();
    for entry in list_files.values() {
        if let Ok(heat) = &entry.parsed
            && !is_system_playlist(entry.id)
            && !is_system_playlist(heat.playlist_id)
        {
            existing_user_by_name
                .entry(heat.name.as_str())
                .or_insert(entry.id);
        }
    }

    let mut matched_existing_ids: HashSet<u32> = HashSet::new();
    let mut creates: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut updates: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut new_top_sort_ids: Vec<u32> = Vec::new();
    let mut created_out: Vec<SyncedPlaylist> = Vec::new();
    let mut updated_out: Vec<SyncedPlaylist> = Vec::new();
    let mut unchanged_out: Vec<SyncedPlaylist> = Vec::new();

    for spec in &specs {
        if let Some(&existing_id) = existing_user_by_name.get(spec.name.as_str()) {
            ensure_no_invalid_id_collision(&scanned, existing_id)?;
            matched_existing_ids.insert(existing_id);
            let target_path = list_file_path(mount, existing_id);
            let heat =
                HeatFile::new_playlist(existing_id, spec.name.clone(), &spec.track_ids, gen_flag);
            let encoded = heat.encode()?;
            let current_bytes = fs::read(&target_path).ok();
            let item = SyncedPlaylist {
                id: existing_id,
                name: spec.name.clone(),
                source: spec.source.clone(),
                track_count: spec.track_ids.len(),
            };
            if current_bytes.as_deref() == Some(encoded.as_slice()) {
                unchanged_out.push(item);
            } else {
                updates.push((target_path, encoded));
                updated_out.push(item);
            }

            if !existing_sort_entries.iter().any(|e| e.id == existing_id) {
                new_top_sort_ids.push(existing_id);
            }
        } else {
            let id = next_id;
            next_id = next_id
                .checked_add(1)
                .ok_or_else(|| Error::InvalidInput("playlist ID space exhausted".to_owned()))?;
            ensure_no_invalid_id_collision(&scanned, id)?;
            let target_path = list_file_path(mount, id);
            if target_path.exists() {
                return Err(Error::InvalidHeat(format!(
                    "refusing to overwrite unexpected existing file at {}",
                    target_path.display()
                )));
            }
            let heat = HeatFile::new_playlist(id, spec.name.clone(), &spec.track_ids, gen_flag);
            let encoded = heat.encode()?;
            creates.push((target_path, encoded));
            new_top_sort_ids.push(id);
            created_out.push(SyncedPlaylist {
                id,
                name: spec.name.clone(),
                source: spec.source.clone(),
                track_count: spec.track_ids.len(),
            });
        }
    }

    let mut deletes: Vec<PathBuf> = Vec::new();
    let mut pruned_ids: HashSet<u32> = HashSet::new();
    let mut pruned_out: Vec<PrunedPlaylist> = Vec::new();

    if opts.prune {
        for entry in list_files.values() {
            if is_system_playlist(entry.id) {
                continue;
            }
            if let Ok(heat) = &entry.parsed
                && is_system_playlist(heat.playlist_id)
            {
                continue;
            }
            if matched_existing_ids.contains(&entry.id) {
                continue;
            }
            ensure_no_invalid_id_collision(&scanned, entry.id)?;
            let name = match &entry.parsed {
                Ok(heat) => heat.name.clone(),
                Err(_) => format!("LISTN_{}", entry.id),
            };
            let removed_from_sort = existing_sort_entries.iter().any(|e| e.id == entry.id);
            pruned_ids.insert(entry.id);
            deletes.push(list_file_path(mount, entry.id));
            pruned_out.push(PrunedPlaylist {
                id: entry.id,
                name,
                removed_from_sort,
            });
        }
    }

    // Place newly created (and previously orphaned synced) playlists deterministically at the top
    // in sorted order, while preserving the existing order for updated/kept playlists.
    let mut final_sort_ids: Vec<u32> =
        Vec::with_capacity(new_top_sort_ids.len() + existing_sort_entries.len());
    let mut seen_sort: HashSet<u32> = HashSet::new();
    for &id in &new_top_sort_ids {
        if seen_sort.insert(id) {
            final_sort_ids.push(id);
        }
    }
    for entry in &existing_sort_entries {
        if pruned_ids.contains(&entry.id) {
            continue;
        }
        if seen_sort.insert(entry.id) {
            final_sort_ids.push(entry.id);
        }
    }

    let new_sort_bytes = HeatFile::new_sort(&final_sort_ids).encode()?;
    let sort_changed =
        !sort_exists || existing_sort_bytes.as_deref() != Some(new_sort_bytes.as_slice());
    let has_changes =
        !creates.is_empty() || !updates.is_empty() || !deletes.is_empty() || sort_changed;

    if opts.dry_run || !has_changes {
        return Ok(SyncOutcome {
            dry_run: opts.dry_run,
            gen_flag,
            created: created_out,
            updated: updated_out,
            unchanged: unchanged_out,
            pruned: pruned_out,
            sort_updated: sort_changed,
            backup_dir: None,
        });
    }

    let backup_dir = if opts.no_backup {
        None
    } else {
        let dir = backup_playlist_dir(mount, opts.backup_root)?;
        if let Some(cb) = opts.on_backup.as_deref_mut() {
            cb(&dir)?;
        }
        Some(dir)
    };

    let target_sort = sort_path(mount);
    let sort_update = sort_changed.then_some((target_sort.as_path(), new_sort_bytes.as_slice()));
    publish_sync_files(ops, &creates, &updates, &deletes, sort_update)?;
    finalize_playlist_dir(&playlist_dir(mount));

    Ok(SyncOutcome {
        dry_run: false,
        gen_flag,
        created: created_out,
        updated: updated_out,
        unchanged: unchanged_out,
        pruned: pruned_out,
        sort_updated: sort_changed,
        backup_dir,
    })
}

fn scan_m3u_dir(m3u_dir: &Path) -> Result<Vec<PathBuf>> {
    let meta = fs::metadata(m3u_dir).map_err(|source| Error::io(m3u_dir, source))?;
    if !meta.is_dir() {
        return Err(Error::InvalidInput(format!(
            "M3U path is not a directory: {}",
            m3u_dir.display()
        )));
    }

    let entries = fs::read_dir(m3u_dir).map_err(|source| Error::io(m3u_dir, source))?;
    let mut files = Vec::new();
    for item in entries {
        let item = item.map_err(|source| Error::io(m3u_dir, source))?;
        let fname = item.file_name();
        if let Some(name_str) = fname.to_str()
            && name_str.starts_with('.')
        {
            continue;
        }
        let path = item.path();
        let is_m3u_ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u") || ext.eq_ignore_ascii_case("m3u8"));
        if !is_m3u_ext {
            continue;
        }
        let file_type = item
            .file_type()
            .map_err(|source| Error::io(&path, source))?;
        if file_type.is_dir() {
            continue;
        }
        if file_type.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        files.push(path);
    }

    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

fn parse_and_resolve_m3u_files(
    files: &[PathBuf],
    mount: &Path,
    db: &MemDb,
) -> (Vec<ParsedM3uSpec>, Vec<String>) {
    let resolver = M3uResolver::new(mount, db);
    let mut errors = Vec::new();
    let mut specs = Vec::new();
    let mut stems_by_lower: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();

    for path in files {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            errors.push(format!(
                "{}: filename stem is not valid UTF-8",
                path.display()
            ));
            continue;
        };

        stems_by_lower
            .entry(stem.to_lowercase())
            .or_default()
            .push((stem.to_owned(), path.clone()));

        if let Err(err) = validate_playlist_name(stem) {
            errors.push(format!("{}: {err}", path.display()));
            continue;
        }

        match resolver.resolve_file(path) {
            Ok(track_ids) => specs.push(ParsedM3uSpec {
                name: stem.to_owned(),
                source: path.clone(),
                track_ids,
            }),
            Err(err) => errors.push(err.to_string()),
        }
    }

    let mut colliding_stems_lower: HashSet<String> = HashSet::new();
    for (lower, group) in &stems_by_lower {
        if group.len() > 1 {
            colliding_stems_lower.insert(lower.clone());
            let names = group
                .iter()
                .map(|(_, p)| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| p.display().to_string())
                })
                .collect::<Vec<_>>()
                .join(", ");
            errors.push(format!(
                "playlist stem collision for {:?}: {names}",
                group[0].0
            ));
        }
    }

    specs.retain(|spec| !colliding_stems_lower.contains(&spec.name.to_lowercase()));
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    (specs, errors)
}

fn validate_sync_specs_against_device(
    specs: &[ParsedM3uSpec],
    scanned: &ScannedListDir,
    prune: bool,
    errors: &mut Vec<String>,
) {
    let list_files = &scanned.canonical;

    // 1. Detect duplicate or case-ambiguous existing user playlists globally, independent of
    //    incoming M3U names (so sync never plans updates or prunes against ambiguous device state).
    let mut existing_user_by_lower: BTreeMap<String, Vec<(u32, &str)>> = BTreeMap::new();
    for entry in list_files.values() {
        if let Ok(heat) = &entry.parsed
            && !is_system_playlist(entry.id)
            && !is_system_playlist(heat.playlist_id)
        {
            existing_user_by_lower
                .entry(heat.name.to_lowercase())
                .or_default()
                .push((entry.id, heat.name.as_str()));
        }
    }

    let mut ambiguous_device_lowers: HashSet<String> = HashSet::new();
    for (lower, group) in &existing_user_by_lower {
        if group.len() > 1 {
            ambiguous_device_lowers.insert(lower.clone());
            let first_name = group[0].1;
            if group.iter().all(|(_, n)| *n == first_name) {
                errors.push(
                    Error::DuplicatePlaylistName {
                        name: first_name.to_owned(),
                        ids: group.iter().map(|(id, _)| *id).collect(),
                    }
                    .to_string(),
                );
            } else {
                let rendered = group
                    .iter()
                    .map(|(id, n)| format!("{n:?} (id:{id})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                errors.push(format!(
                    "ambiguous existing device playlists differing only in case: {rendered}; remove duplicates with `ltos-playlist delete id:<ID>`"
                ));
            }
        }
    }

    // 2. Validate incoming M3U playlist names against system playlists and single case-variant matches.
    for spec in specs {
        let name = &spec.name;
        let name_lower = name.to_lowercase();

        if let Some(sys_id) = parse_listn_prefix_id(name)
            && is_system_playlist(sys_id)
        {
            errors.push(
                Error::SystemPlaylistRefused {
                    id: sys_id,
                    name: name.clone(),
                }
                .to_string(),
            );
            continue;
        }

        let mut system_conflict = false;
        for entry in list_files.values() {
            let Ok(heat) = &entry.parsed else {
                continue;
            };
            let is_sys = is_system_playlist(entry.id) || is_system_playlist(heat.playlist_id);
            if is_sys && heat.name.to_lowercase() == name_lower {
                errors.push(
                    Error::SystemPlaylistRefused {
                        id: entry.id,
                        name: heat.name.clone(),
                    }
                    .to_string(),
                );
                system_conflict = true;
                break;
            }
        }

        if system_conflict || ambiguous_device_lowers.contains(&name_lower) {
            continue;
        }

        if let Some(group) = existing_user_by_lower.get(&name_lower)
            && let [(id, existing_name)] = group.as_slice()
            && *existing_name != name.as_str()
        {
            errors.push(format!(
                "ambiguous playlist name {name:?}: device already has {existing_name:?} (id:{id}) differing only in case"
            ));
        }
    }

    // 3. When pruning (typically with --force), never prune while unreadable or malformed LISTN_* exist.
    if prune {
        for entry in list_files.values() {
            if !is_system_playlist(entry.id) && entry.parsed.is_err() {
                errors.push(format!(
                    "cannot prune unreadable user playlist Playlist/LISTN_{}; inspect or remove it explicitly with `ltos-playlist delete id:{} --force`",
                    entry.id, entry.id
                ));
            }
        }
        for inv in &scanned.invalid_files {
            errors.push(format!(
                "cannot prune while malformed playlist file Playlist/{} exists ({})",
                inv.file_name, inv.reason
            ));
        }
    }
}

fn ensure_no_invalid_id_collision(scanned: &ScannedListDir, target_id: u32) -> Result<()> {
    if let Some(inv) = scanned
        .invalid_files
        .iter()
        .find(|inv| inv.parsed_id == Some(target_id))
    {
        return Err(Error::InvalidHeat(format!(
            "Playlist/{}: {} (resolve colliding filename before modifying playlist ID {target_id})",
            inv.file_name, inv.reason
        )));
    }
    Ok(())
}

fn publish_set_files(
    ops: &dyn PublishOps,
    list_path: &Path,
    playlist_bytes: &[u8],
    list_existed: bool,
    sort_path: &Path,
    sort_bytes: &[u8],
) -> Result<()> {
    let staged_list = ops
        .stage(list_path, playlist_bytes)
        .map_err(|err| Error::io(list_path, err))?;

    let staged_sort = match ops.stage(sort_path, sort_bytes) {
        Ok(path) => path,
        Err(err) => {
            let _ = ops.remove(&staged_list);
            return Err(Error::io(sort_path, err));
        }
    };

    let parked_list = if list_existed {
        let park = recovery_sibling_path(list_path).map_err(|err| Error::io(list_path, err))?;
        if let Err(err) = ops.rename(list_path, &park) {
            let _ = ops.remove(&staged_list);
            let _ = ops.remove(&staged_sort);
            return Err(Error::io(list_path, err));
        }
        Some(park)
    } else {
        None
    };

    if let Err(err) = ops.rename(&staged_list, list_path) {
        let _ = ops.remove(&staged_list);
        let _ = ops.remove(&staged_sort);
        if let Some(park) = parked_list
            && let Err(rb_err) = ops.rename(&park, list_path)
        {
            return Err(Error::RollbackFailed {
                primary_path: list_path.to_path_buf(),
                primary_error: err.to_string(),
                target_path: list_path.to_path_buf(),
                rollback_error: rb_err.to_string(),
                recovery_path: Some(park),
            });
        }
        return Err(Error::io(list_path, err));
    }

    if let Err(err) = ops.rename(&staged_sort, sort_path) {
        let _ = ops.remove(&staged_sort);
        // Roll back the playlist mutation so both files remain consistent; report any rollback
        // failure together with the surviving recovery path rather than discarding it.
        if let Some(park) = parked_list {
            if let Err(rb_err) = ops.rename(&park, list_path) {
                return Err(Error::RollbackFailed {
                    primary_path: sort_path.to_path_buf(),
                    primary_error: err.to_string(),
                    target_path: list_path.to_path_buf(),
                    rollback_error: rb_err.to_string(),
                    recovery_path: Some(park),
                });
            }
        } else if let Err(rb_err) = ops.remove(list_path) {
            return Err(Error::RollbackFailed {
                primary_path: sort_path.to_path_buf(),
                primary_error: err.to_string(),
                target_path: list_path.to_path_buf(),
                rollback_error: rb_err.to_string(),
                recovery_path: None,
            });
        }
        return Err(Error::io(sort_path, err));
    }

    if let Some(park) = &parked_list {
        let _ = ops.remove(park);
    }

    Ok(())
}

fn publish_delete_files(
    ops: &dyn PublishOps,
    list_path: &Path,
    sort_update: Option<(&Path, &[u8])>,
) -> Result<()> {
    let Some((sort_path, sort_bytes)) = sort_update else {
        return ops
            .remove(list_path)
            .map_err(|err| Error::io(list_path, err));
    };

    let staged_sort = ops
        .stage(sort_path, sort_bytes)
        .map_err(|err| Error::io(sort_path, err))?;
    let parked_list = recovery_sibling_path(list_path).map_err(|err| Error::io(list_path, err))?;

    if let Err(err) = ops.rename(list_path, &parked_list) {
        let _ = ops.remove(&staged_sort);
        return Err(Error::io(list_path, err));
    }

    if let Err(err) = ops.rename(&staged_sort, sort_path) {
        let _ = ops.remove(&staged_sort);
        if let Err(rb_err) = ops.rename(&parked_list, list_path) {
            return Err(Error::RollbackFailed {
                primary_path: sort_path.to_path_buf(),
                primary_error: err.to_string(),
                target_path: list_path.to_path_buf(),
                rollback_error: rb_err.to_string(),
                recovery_path: Some(parked_list),
            });
        }
        return Err(Error::io(sort_path, err));
    }

    let _ = ops.remove(&parked_list);
    Ok(())
}

fn publish_sync_files(
    ops: &dyn PublishOps,
    creates: &[(PathBuf, Vec<u8>)],
    updates: &[(PathBuf, Vec<u8>)],
    deletes: &[PathBuf],
    sort_update: Option<(&Path, &[u8])>,
) -> Result<()> {
    // Phase 1: stage all new/updated files before mutating any live target.
    let mut staged_updates: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(updates.len());
    let mut staged_creates: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(creates.len());
    let mut staged_sort: Option<(PathBuf, PathBuf)> = None;

    let stage_result: Result<()> = (|| {
        for (target, bytes) in updates {
            let staged = ops
                .stage(target, bytes)
                .map_err(|err| Error::io(target, err))?;
            staged_updates.push((target.clone(), staged));
        }
        for (target, bytes) in creates {
            let staged = ops
                .stage(target, bytes)
                .map_err(|err| Error::io(target, err))?;
            staged_creates.push((target.clone(), staged));
        }
        if let Some((sort_target, sort_bytes)) = sort_update {
            let staged = ops
                .stage(sort_target, sort_bytes)
                .map_err(|err| Error::io(sort_target, err))?;
            staged_sort = Some((sort_target.to_path_buf(), staged));
        }
        Ok(())
    })();

    if let Err(err) = stage_result {
        for (_, staged) in &staged_updates {
            let _ = ops.remove(staged);
        }
        for (_, staged) in &staged_creates {
            let _ = ops.remove(staged);
        }
        if let Some((_, staged)) = &staged_sort {
            let _ = ops.remove(staged);
        }
        return Err(err);
    }

    // Track unconsumed staged temp files so rollback cleans up all remaining staged files.
    let mut unconsumed_staged: Vec<PathBuf> = staged_updates
        .iter()
        .map(|(_, s)| s.clone())
        .chain(staged_creates.iter().map(|(_, s)| s.clone()))
        .chain(staged_sort.iter().map(|(_, s)| s.clone()))
        .collect();

    let mut parked_updates: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut placed_creates: Vec<PathBuf> = Vec::new();
    let mut parked_deletes: Vec<(PathBuf, PathBuf)> = Vec::new();

    let rollback = |primary_path: &Path,
                    primary_err: io::Error,
                    unconsumed: &[PathBuf],
                    parked_updates: &[(PathBuf, PathBuf)],
                    placed_creates: &[PathBuf],
                    parked_deletes: &[(PathBuf, PathBuf)]|
     -> Error {
        for staged in unconsumed {
            let _ = ops.remove(staged);
        }

        let mut failures: Vec<(PathBuf, String, Option<PathBuf>)> = Vec::new();

        for (target, park) in parked_deletes.iter().rev() {
            if let Err(rb_err) = ops.rename(park, target) {
                failures.push((target.clone(), rb_err.to_string(), Some(park.clone())));
            }
        }
        for target in placed_creates.iter().rev() {
            if let Err(rb_err) = ops.remove(target) {
                failures.push((target.clone(), rb_err.to_string(), None));
            }
        }
        for (target, park) in parked_updates.iter().rev() {
            if let Err(rb_err) = ops.rename(park, target) {
                failures.push((target.clone(), rb_err.to_string(), Some(park.clone())));
            }
        }

        if let Some((first_target, first_err, first_recovery)) = failures.first() {
            let rollback_error = if failures.len() == 1 {
                first_err.clone()
            } else {
                failures
                    .iter()
                    .map(|(t, e, rec)| match rec {
                        Some(r) => format!("{}: {e} (preserved at {})", t.display(), r.display()),
                        None => format!("{}: {e}", t.display()),
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            Error::RollbackFailed {
                primary_path: primary_path.to_path_buf(),
                primary_error: primary_err.to_string(),
                target_path: first_target.clone(),
                rollback_error,
                recovery_path: first_recovery.clone(),
            }
        } else {
            Error::io(primary_path, primary_err)
        }
    };

    // Phase 2: apply updates, creates, deletes, and commit PlayListN_Sort last.
    for (target, staged) in &staged_updates {
        let park = match recovery_sibling_path(target) {
            Ok(p) => p,
            Err(err) => {
                return Err(rollback(
                    target,
                    err,
                    &unconsumed_staged,
                    &parked_updates,
                    &placed_creates,
                    &parked_deletes,
                ));
            }
        };
        if let Err(err) = ops.rename(target, &park) {
            return Err(rollback(
                target,
                err,
                &unconsumed_staged,
                &parked_updates,
                &placed_creates,
                &parked_deletes,
            ));
        }
        parked_updates.push((target.clone(), park));

        if let Err(err) = ops.rename(staged, target) {
            return Err(rollback(
                target,
                err,
                &unconsumed_staged,
                &parked_updates,
                &placed_creates,
                &parked_deletes,
            ));
        }
        unconsumed_staged.retain(|p| p != staged);
    }

    for (target, staged) in &staged_creates {
        if let Err(err) = ops.rename(staged, target) {
            return Err(rollback(
                target,
                err,
                &unconsumed_staged,
                &parked_updates,
                &placed_creates,
                &parked_deletes,
            ));
        }
        unconsumed_staged.retain(|p| p != staged);
        placed_creates.push(target.clone());
    }

    for target in deletes {
        let park = match recovery_sibling_path(target) {
            Ok(p) => p,
            Err(err) => {
                return Err(rollback(
                    target,
                    err,
                    &unconsumed_staged,
                    &parked_updates,
                    &placed_creates,
                    &parked_deletes,
                ));
            }
        };
        if let Err(err) = ops.rename(target, &park) {
            return Err(rollback(
                target,
                err,
                &unconsumed_staged,
                &parked_updates,
                &placed_creates,
                &parked_deletes,
            ));
        }
        parked_deletes.push((target.clone(), park));
    }

    if let Some((sort_target, staged)) = &staged_sort {
        if let Err(err) = ops.rename(staged, sort_target) {
            return Err(rollback(
                sort_target,
                err,
                &unconsumed_staged,
                &parked_updates,
                &placed_creates,
                &parked_deletes,
            ));
        }
        unconsumed_staged.retain(|p| p != staged);
    }

    for (_, park) in &parked_updates {
        let _ = ops.remove(park);
    }
    for (_, park) in &parked_deletes {
        let _ = ops.remove(park);
    }

    Ok(())
}

pub fn allocate_next_playlist_id(mount: &Path) -> Result<u32> {
    let scanned = scan_list_files(mount)?;
    allocate_next_playlist_id_with_lists(mount, &scanned)
}

fn allocate_next_playlist_id_with_lists(mount: &Path, scanned: &ScannedListDir) -> Result<u32> {
    let mut max_id = SYSTEM_MAX_ID;

    for entry in scanned.canonical.values() {
        max_id = max_id.max(entry.id);
        if let Ok(heat) = &entry.parsed {
            max_id = max_id.max(heat.playlist_id);
        }
    }
    for inv in &scanned.invalid_files {
        if let Some(id) = inv.parsed_id {
            max_id = max_id.max(id);
        }
    }

    let newly_dir = newlylist_dir(mount);
    match fs::read_dir(&newly_dir) {
        Ok(entries) => {
            for item in entries {
                let item = item.map_err(|source| Error::io(&newly_dir, source))?;
                let fname = item.file_name();
                let Some(fname_str) = fname.to_str() else {
                    continue;
                };
                if fname_str.starts_with('.') {
                    continue;
                }
                if let Some(id_str) = strip_ascii_prefix_ignore_case(fname_str, "newlyl_")
                    && let Ok(id) = id_str.parse::<u32>()
                {
                    max_id = max_id.max(id);
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(Error::io(&newly_dir, err)),
    }

    if let Ok(Some(sort)) = read_valid_sort_file(mount) {
        for entry in &sort.entries {
            max_id = max_id.max(entry.id);
        }
    }

    max_id
        .checked_add(1)
        .ok_or_else(|| Error::InvalidInput("playlist ID space exhausted".to_owned()))
}

pub fn resolve_gen_flag_for_mount(mount: &Path) -> Result<u16> {
    let scanned = scan_list_files(mount)?;
    Ok(resolve_gen_flag(mount, &scanned.canonical))
}

fn resolve_gen_flag(mount: &Path, list_files: &BTreeMap<u32, LoadedListEntry>) -> u16 {
    if let Ok(bytes) = fs::read(system_data_path(mount))
        && let Some(&b) = bytes.get(0x4e)
        && b != 0
    {
        return u16::from(b);
    }

    let max_user_flag = list_files
        .values()
        .filter(|entry| !is_system_playlist(entry.id))
        .filter_map(|entry| entry.parsed.as_ref().ok())
        .flat_map(|heat| heat.entries.iter().map(|e| e.flag))
        .max()
        .unwrap_or(0);

    if max_user_flag != 0 {
        return max_user_flag;
    }

    DEFAULT_GEN_FLAG
}

pub fn backup_playlist_dir(mount: &Path, backup_root: Option<&Path>) -> Result<PathBuf> {
    let src = playlist_dir(mount);
    if !src.is_dir() {
        return Err(Error::io(
            &src,
            io::Error::new(io::ErrorKind::NotFound, "Playlist directory does not exist"),
        ));
    }

    let root = match backup_root {
        Some(path) => path.to_path_buf(),
        None => default_backup_root(),
    };
    fs::create_dir_all(&root).map_err(|source| Error::io(&root, source))?;

    let stamp = format_utc_timestamp();
    let mut dest_parent = root.join(&stamp);
    let mut suffix = 1u32;
    while dest_parent.exists() {
        dest_parent = root.join(format!("{stamp}-{suffix}"));
        suffix += 1;
    }

    let dest_playlist = dest_parent.join("Playlist");
    copy_dir_recursive(&src, &dest_playlist)?;
    Ok(dest_parent)
}

pub fn default_backup_root() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("ltos-playlist")
                .join("backups");
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("ltos-playlist").join("backups");
        }
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("ltos-playlist").join("backups");
        }
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join(".cache")
                .join("ltos-playlist")
                .join("backups");
        }
    }

    env::temp_dir().join("ltos-playlist-backups")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).map_err(|source| Error::io(dst, source))?;
    let entries = fs::read_dir(src).map_err(|source| Error::io(src, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| Error::io(src, source))?;
        let fname = entry.file_name();
        if let Some(name_str) = fname.to_str()
            && (name_str.starts_with("._")
                || name_str.starts_with(TMP_FILE_PREFIX)
                || name_str == LOCK_FILE_NAME)
        {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&fname);
        let file_type = entry
            .file_type()
            .map_err(|source| Error::io(&from, source))?;
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to).map_err(|source| Error::io(&to, source))?;
        }
    }
    Ok(())
}

fn apply_sort_placement(
    entries: &mut Vec<HeatEntry>,
    playlist_id: u32,
    created: bool,
    placement: SortPlacement,
) -> usize {
    let sort_entry = HeatEntry {
        id: playlist_id,
        entry_type: ENTRY_TYPE_PLAYLIST,
        flag: 0,
    };

    let existing_pos = entries.iter().position(|e| e.id == playlist_id);

    match placement {
        SortPlacement::KeepOrTop => {
            if !created && let Some(pos) = existing_pos {
                entries[pos] = sort_entry;
                // Deduplicate any stray repeated entries for this ID after `pos`.
                let mut idx = pos + 1;
                while idx < entries.len() {
                    if entries[idx].id == playlist_id {
                        entries.remove(idx);
                    } else {
                        idx += 1;
                    }
                }
                return pos;
            }
            entries.retain(|e| e.id != playlist_id);
            entries.insert(0, sort_entry);
            0
        }
        SortPlacement::Top => {
            entries.retain(|e| e.id != playlist_id);
            entries.insert(0, sort_entry);
            0
        }
        SortPlacement::Bottom => {
            entries.retain(|e| e.id != playlist_id);
            entries.push(sort_entry);
            entries.len() - 1
        }
    }
}

fn read_raw_sort_file(mount: &Path) -> Result<Option<HeatFile>> {
    let path = sort_path(mount);
    match fs::read(&path) {
        Ok(bytes) => HeatFile::parse(&bytes).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::io(&path, err)),
    }
}

fn read_valid_sort_file(mount: &Path) -> Result<Option<HeatFile>> {
    let Some(sort) = read_raw_sort_file(mount)? else {
        return Ok(None);
    };
    if !sort.crc_valid() {
        return Err(Error::InvalidHeat(
            "existing PlayListN_Sort has an invalid CRC-32; refusing to overwrite".to_owned(),
        ));
    }
    sort.validate_as_sort()?;
    Ok(Some(sort))
}

fn scan_list_files(mount: &Path) -> Result<ScannedListDir> {
    let dir = playlist_dir(mount);
    let mut canonical = BTreeMap::new();
    let mut invalid_files = Vec::new();
    let entries = fs::read_dir(&dir).map_err(|source| Error::io(&dir, source))?;

    for item in entries {
        let item = item.map_err(|source| Error::io(&dir, source))?;
        let fname = item.file_name();
        let raw = fname.as_encoded_bytes();
        if raw.starts_with(b".") {
            continue;
        }
        if raw.len() < 6 || !raw[..6].eq_ignore_ascii_case(b"listn_") {
            continue;
        }

        let Some(fname_str) = fname.to_str() else {
            invalid_files.push(InvalidListFile {
                file_name: fname.to_string_lossy().into_owned(),
                parsed_id: None,
                reason: "non-UTF-8 playlist filename".to_owned(),
            });
            continue;
        };

        let Some(suffix) = strip_ascii_prefix_ignore_case(fname_str, "listn_") else {
            continue;
        };
        let Ok(id) = suffix.parse::<u32>() else {
            invalid_files.push(InvalidListFile {
                file_name: fname_str.to_owned(),
                parsed_id: None,
                reason: "malformed playlist filename (expected canonical LISTN_<id>)".to_owned(),
            });
            continue;
        };

        let canonical_name = format!("LISTN_{id}");
        if fname_str != canonical_name {
            let reason = if !fname_str.starts_with("LISTN_") {
                format!("non-canonical playlist filename case (expected {canonical_name})")
            } else {
                format!("non-canonical playlist filename (expected {canonical_name})")
            };
            invalid_files.push(InvalidListFile {
                file_name: fname_str.to_owned(),
                parsed_id: Some(id),
                reason,
            });
            continue;
        }

        if canonical.contains_key(&id) {
            invalid_files.push(InvalidListFile {
                file_name: fname_str.to_owned(),
                parsed_id: Some(id),
                reason: format!("duplicate playlist filename for ID {id}"),
            });
            continue;
        }

        let path = item.path();
        let parsed = match fs::read(&path) {
            Ok(bytes) => HeatFile::parse(&bytes),
            Err(source) => Err(Error::io(&path, source)),
        };
        canonical.insert(id, LoadedListEntry { id, parsed });
    }

    invalid_files.sort_by(|a, b| a.file_name.cmp(&b.file_name));

    Ok(ScannedListDir {
        canonical,
        invalid_files,
    })
}

fn summarize_loaded_entry(entry: &LoadedListEntry, orphan: bool) -> PlaylistSummary {
    match &entry.parsed {
        Ok(heat) => {
            let id_matches = heat.playlist_id == entry.id;
            let error = if id_matches {
                None
            } else {
                Some(format!(
                    "header playlist_id {} does not match filename LISTN_{}",
                    heat.playlist_id, entry.id
                ))
            };
            PlaylistSummary {
                id: entry.id,
                name: heat.name.clone(),
                track_count: heat.entries.len(),
                is_system: is_system_playlist(entry.id),
                orphan,
                missing_file: false,
                crc_valid: heat.crc_valid() && id_matches,
                header_crc_valid: heat.header_crc_valid,
                payload_crc_valid: heat.payload_crc_valid,
                error,
            }
        }
        Err(err) => PlaylistSummary {
            id: entry.id,
            name: format!("LISTN_{}", entry.id),
            track_count: 0,
            is_system: is_system_playlist(entry.id),
            orphan,
            missing_file: false,
            crc_valid: false,
            header_crc_valid: false,
            payload_crc_valid: false,
            error: Some(err.to_string()),
        },
    }
}

fn resolve_playlist<'a>(
    list_files: &'a BTreeMap<u32, LoadedListEntry>,
    query: &str,
) -> Result<(u32, &'a HeatFile)> {
    // Explicit unambiguous selector: `id:<ID>` always matches by numeric ID only.
    if let Some(id_str) = query.strip_prefix("id:") {
        let id = id_str.parse::<u32>().map_err(|_| {
            Error::InvalidInput(format!(
                "invalid playlist ID selector {query:?}: expected id:<numeric_id>"
            ))
        })?;
        return match list_files.get(&id) {
            Some(entry) => match &entry.parsed {
                Ok(heat) => Ok((id, heat)),
                Err(err) => Err(Error::InvalidHeat(format!("LISTN_{id}: {err}"))),
            },
            None => Err(Error::PlaylistNotFound(query.to_owned())),
        };
    }

    // Explicit selector: `name:<NAME>` always matches by display name only.
    if let Some(name_query) = query.strip_prefix("name:") {
        return resolve_playlist_by_name_only(list_files, name_query, query);
    }

    let id_candidate = parse_numeric_or_listn_id(query).filter(|id| list_files.contains_key(id));

    let exact_name_ids: Vec<u32> = list_files
        .values()
        .filter(|e| e.parsed.as_ref().is_ok_and(|h| h.name == query))
        .map(|e| e.id)
        .collect();

    let name_ids = if !exact_name_ids.is_empty() {
        exact_name_ids
    } else {
        let query_lower = query.to_lowercase();
        list_files
            .values()
            .filter(|e| {
                e.parsed
                    .as_ref()
                    .is_ok_and(|h| h.name.to_lowercase() == query_lower)
            })
            .map(|e| e.id)
            .collect()
    };

    let mut candidate_ids = Vec::new();
    if let Some(id) = id_candidate {
        candidate_ids.push(id);
    }
    for id in name_ids {
        if !candidate_ids.contains(&id) {
            candidate_ids.push(id);
        }
    }

    match candidate_ids.as_slice() {
        [] => Err(Error::PlaylistNotFound(query.to_owned())),
        [id] => match &list_files[id].parsed {
            Ok(heat) => Ok((*id, heat)),
            Err(err) => Err(Error::InvalidHeat(format!("LISTN_{id}: {err}"))),
        },
        many => {
            let matches = many
                .iter()
                .map(|id| {
                    let display_name = match &list_files[id].parsed {
                        Ok(heat) => heat.name.clone(),
                        Err(_) => format!("<unreadable LISTN_{id}>"),
                    };
                    (*id, display_name)
                })
                .collect();
            Err(Error::AmbiguousPlaylist {
                query: query.to_owned(),
                matches,
            })
        }
    }
}

fn resolve_playlist_by_name_only<'a>(
    list_files: &'a BTreeMap<u32, LoadedListEntry>,
    name_query: &str,
    original_query: &str,
) -> Result<(u32, &'a HeatFile)> {
    let exact: Vec<(u32, &HeatFile)> = list_files
        .values()
        .filter_map(|e| e.parsed.as_ref().ok().map(|h| (e.id, h)))
        .filter(|(_, h)| h.name == name_query)
        .collect();
    match exact.as_slice() {
        [(id, heat)] => return Ok((*id, *heat)),
        many if many.len() > 1 => {
            return Err(Error::AmbiguousPlaylist {
                query: original_query.to_owned(),
                matches: many.iter().map(|(id, h)| (*id, h.name.clone())).collect(),
            });
        }
        _ => {}
    }

    let query_lower = name_query.to_lowercase();
    let ci: Vec<(u32, &HeatFile)> = list_files
        .values()
        .filter_map(|e| e.parsed.as_ref().ok().map(|h| (e.id, h)))
        .filter(|(_, h)| h.name.to_lowercase() == query_lower)
        .collect();
    match ci.as_slice() {
        [(id, heat)] => Ok((*id, *heat)),
        many if many.len() > 1 => Err(Error::AmbiguousPlaylist {
            query: original_query.to_owned(),
            matches: many.iter().map(|(id, h)| (*id, h.name.clone())).collect(),
        }),
        _ => Err(Error::PlaylistNotFound(original_query.to_owned())),
    }
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, ascii_prefix: &str) -> Option<&'a str> {
    let head = s.get(..ascii_prefix.len())?;
    if head.eq_ignore_ascii_case(ascii_prefix) {
        s.get(ascii_prefix.len()..)
    } else {
        None
    }
}

fn parse_listn_prefix_id(s: &str) -> Option<u32> {
    strip_ascii_prefix_ignore_case(s, "listn_")?
        .parse::<u32>()
        .ok()
}

fn parse_numeric_or_listn_id(s: &str) -> Option<u32> {
    s.parse::<u32>().ok().or_else(|| parse_listn_prefix_id(s))
}

fn parse_explicit_or_plain_id(s: &str) -> Option<u32> {
    if let Some(rest) = s.strip_prefix("id:") {
        rest.parse::<u32>().ok()
    } else {
        parse_numeric_or_listn_id(s)
    }
}

fn temp_sibling_path(target: &Path, tag: &str) -> io::Result<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path has no parent: {}", target.display()),
        )
    })?;
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        "{TMP_FILE_PREFIX}{tag}-{}-{seq}",
        std::process::id()
    )))
}

fn recovery_sibling_path(target: &Path) -> io::Result<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path has no parent: {}", target.display()),
        )
    })?;
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("LISTN");
    let stamp = format_utc_timestamp();
    loop {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{RECOVERY_FILE_PREFIX}{stem}-{stamp}-{seq}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
}

fn finalize_playlist_dir(playlist_dir: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("dot_clean")
            .arg("-m")
            .arg(playlist_dir)
            .status();
    }

    #[cfg(not(target_os = "macos"))]
    let _ = playlist_dir;

    #[cfg(unix)]
    {
        let _ = std::process::Command::new("sync").status();
    }
}

fn format_utc_timestamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let millis = dur.subsec_millis();
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}-p{}",
        std::process::id()
    )
}

// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::heat::USER_MIN_ID;

    struct FailingSortRenameOps {
        sort_target: PathBuf,
        fail_stage_sort: bool,
    }

    impl PublishOps for FailingSortRenameOps {
        fn stage(&self, target: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
            if self.fail_stage_sort && target == self.sort_target {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "simulated full volume while staging PlayListN_Sort",
                ));
            }
            RealPublishOps.stage(target, bytes)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if !self.fail_stage_sort && to == self.sort_target {
                return Err(io::Error::other(
                    "simulated rename failure on PlayListN_Sort",
                ));
            }
            RealPublishOps.rename(from, to)
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            RealPublishOps.remove(path)
        }
    }

    fn make_temp_mount(label: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "ltos-store-unit-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Playlist")).unwrap();
        dir
    }

    fn write_named_memdb(mount: &Path, tracks: &[(u32, &str)]) -> MemDb {
        let mut memdb_bytes = vec![0u8; crate::memdb::PAGE_SIZE * 2];
        for (i, &(tid, fname)) in tracks.iter().enumerate() {
            let title = format!("Track {tid}");
            let fname_u16: Vec<u8> = fname.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let title_u16: Vec<u8> = title.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let title_off = 0x44 + fname_u16.len() + 2;
            let rec_len = title_off + title_u16.len() + 2;
            let page_base = crate::memdb::PAGE_SIZE;
            let rec_off = 0x1000 + i * 0x200;
            let slot_dir_off = i * 2;
            let raw_slot = 0x8000u16 | (rec_off as u16);
            memdb_bytes[page_base + slot_dir_off..page_base + slot_dir_off + 2]
                .copy_from_slice(&raw_slot.to_le_bytes());
            let rec = &mut memdb_bytes[page_base + rec_off..page_base + rec_off + rec_len];
            rec[0x3e..0x40].copy_from_slice(&(fname_u16.len() as u16).to_le_bytes());
            rec[0x40..0x42].copy_from_slice(&(title_u16.len() as u16).to_le_bytes());
            rec[0x42..0x44].copy_from_slice(&(title_off as u16).to_le_bytes());
            rec[0x44..0x44 + fname_u16.len()].copy_from_slice(&fname_u16);
            rec[title_off..title_off + title_u16.len()].copy_from_slice(&title_u16);

            let desc_off = i * 20;
            let desc = &mut memdb_bytes[desc_off..desc_off + 20];
            desc[0..4].copy_from_slice(&tid.to_le_bytes());
            desc[4..6].copy_from_slice(&0u16.to_le_bytes());
            desc[6..8].copy_from_slice(&((slot_dir_off * 2) as u16).to_le_bytes());
            desc[8..10].copy_from_slice(&(rec_len as u16).to_le_bytes());
            desc[10] = 0x00;
            desc[11] = 0x80;
            desc[16] = 0x38;
            desc[19] = 0x80;
        }
        fs::create_dir_all(mount.join("MEDIA_SYSTEM")).unwrap();
        fs::write(memdb_path(mount), &memdb_bytes).unwrap();
        MemDb::parse(&memdb_bytes).unwrap()
    }

    fn write_minimal_memdb(mount: &Path, track_ids: &[u32]) -> MemDb {
        let owned: Vec<(u32, String)> = track_ids
            .iter()
            .map(|&tid| (tid, format!("track_{tid}.flac")))
            .collect();
        let pairs: Vec<(u32, &str)> = owned.iter().map(|(tid, s)| (*tid, s.as_str())).collect();
        write_named_memdb(mount, &pairs)
    }

    fn assert_no_temp_files(playlist_dir: &Path) {
        for entry in fs::read_dir(playlist_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(TMP_FILE_PREFIX),
                "leaked temporary file: {name}"
            );
        }
    }

    #[test]
    fn rollback_preserves_original_bytes_on_sort_stage_and_rename_failures() {
        let mount = make_temp_mount("rollback");
        let list_path = list_file_path(&mount, USER_MIN_ID);
        let sort_file = sort_path(&mount);

        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "ORIG".to_owned(), &[10, 20], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        let new_list = HeatFile::new_playlist(USER_MIN_ID, "ORIG".to_owned(), &[30], 0x31)
            .encode()
            .unwrap();
        let new_sort = HeatFile::new_sort(&[USER_MIN_ID, USER_MIN_ID + 1])
            .encode()
            .unwrap();

        // 1. Update fails while staging PlayListN_Sort -> original files untouched.
        let stage_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: true,
        };
        assert!(
            publish_set_files(
                &stage_fail,
                &list_path,
                &new_list,
                true,
                &sort_file,
                &new_sort
            )
            .is_err()
        );
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 2. Update fails on second rename (PlayListN_Sort) -> original LISTN and sort survive byte-for-byte.
        let rename_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: false,
        };
        assert!(
            publish_set_files(
                &rename_fail,
                &list_path,
                &new_list,
                true,
                &sort_file,
                &new_sort
            )
            .is_err()
        );
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 3. Create fails on second rename -> newly created LISTN is removed (not orphaned).
        let created_path = list_file_path(&mount, USER_MIN_ID + 1);
        let created_bytes = HeatFile::new_playlist(USER_MIN_ID + 1, "NEW".to_owned(), &[10], 0x31)
            .encode()
            .unwrap();
        assert!(
            publish_set_files(
                &rename_fail,
                &created_path,
                &created_bytes,
                false,
                &sort_file,
                &new_sort,
            )
            .is_err()
        );
        assert!(!created_path.exists());
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 4. Delete fails on PlayListN_Sort rename -> original LISTN and sort survive byte-for-byte.
        let empty_sort = HeatFile::new_sort(&[]).encode().unwrap();
        assert!(
            publish_delete_files(&rename_fail, &list_path, Some((&sort_file, &empty_sort)))
                .is_err()
        );
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 5. Delete fails while staging PlayListN_Sort -> original LISTN and sort survive byte-for-byte.
        assert!(
            publish_delete_files(&stage_fail, &list_path, Some((&sort_file, &empty_sort))).is_err()
        );
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        let _ = fs::remove_dir_all(&mount);
    }

    #[test]
    fn delete_with_no_backup_rolls_back_and_remains_retryable_on_sort_failure() {
        let mount = make_temp_mount("delete-rollback-retry");
        let _db = write_minimal_memdb(&mount, &[10, 20]);
        let list_path = list_file_path(&mount, USER_MIN_ID);
        let sort_file = sort_path(&mount);

        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[10, 20], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        let rename_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: false,
        };
        let mut opts = DeleteOptions {
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        };
        assert!(delete_playlist_with_ops(&mount, "MIX_A", &mut opts, &rename_fail).is_err());

        // Original playlist and sort bytes survive intact.
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // Retrying delete with working filesystem succeeds cleanly (not PlaylistNotFound).
        let outcome = delete_playlist(&mount, "MIX_A", &mut opts).expect("retry delete succeeds");
        assert!(outcome.removed_from_sort);
        assert!(!list_path.exists());
        let final_sort = HeatFile::parse(&fs::read(&sort_file).unwrap()).unwrap();
        assert!(final_sort.crc_valid());
        assert!(final_sort.entries.is_empty());

        let _ = fs::remove_dir_all(&mount);
    }

    #[test]
    fn set_with_no_backup_rolls_back_and_survives_on_sort_failure() {
        let mount = make_temp_mount("set-rollback");
        let _db = write_minimal_memdb(&mount, &[10, 20]);
        let list_path = list_file_path(&mount, USER_MIN_ID);
        let sort_file = sort_path(&mount);

        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[10], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        let rename_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: false,
        };
        let mut opts = SetOptions {
            placement: SortPlacement::KeepOrTop,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        };
        assert!(
            set_playlist_with_ops(
                &mount,
                "MIX_A",
                SetTrackSource::Ids(&[20]),
                &mut opts,
                &rename_fail
            )
            .is_err()
        );
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        let _ = fs::remove_dir_all(&mount);
    }

    #[test]
    fn sync_rolls_back_creates_updates_and_prunes_on_sort_failure() {
        let mount = make_temp_mount("sync-rollback");
        let m3u_dir = make_temp_mount("sync-rollback-m3u");
        let _db = write_minimal_memdb(&mount, &[10, 20, 30]);

        let update_id = USER_MIN_ID;
        let prune_id = USER_MIN_ID + 1;
        let create_id = USER_MIN_ID + 2;

        let orig_upd = HeatFile::new_playlist(update_id, "UpdateMe".to_owned(), &[10], 0x31)
            .encode()
            .unwrap();
        let orig_prune = HeatFile::new_playlist(prune_id, "PruneMe".to_owned(), &[20], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[update_id, prune_id]).encode().unwrap();

        let upd_path = list_file_path(&mount, update_id);
        let prune_path = list_file_path(&mount, prune_id);
        let create_path = list_file_path(&mount, create_id);
        let sort_file = sort_path(&mount);

        fs::write(&upd_path, &orig_upd).unwrap();
        fs::write(&prune_path, &orig_prune).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        fs::write(m3u_dir.join("UpdateMe.m3u"), "track_30.flac\n").unwrap();
        fs::write(
            m3u_dir.join("CreateMe.m3u8"),
            "track_10.flac\ntrack_20.flac\n",
        )
        .unwrap();

        // 1. Fail on PlayListN_Sort rename after update + create + prune park.
        let rename_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: false,
        };
        let mut opts = SyncOptions {
            prune: true,
            dry_run: false,
            no_backup: true,
            force: false,
            backup_root: None,
            on_backup: None,
        };
        assert!(sync_playlists_with_ops(&mount, &m3u_dir, &mut opts, &rename_fail).is_err());

        assert_eq!(fs::read(&upd_path).unwrap(), orig_upd);
        assert_eq!(fs::read(&prune_path).unwrap(), orig_prune);
        assert!(!create_path.exists());
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 2. Fail on staging PlayListN_Sort -> zero live targets touched.
        let stage_fail = FailingSortRenameOps {
            sort_target: sort_file.clone(),
            fail_stage_sort: true,
        };
        assert!(sync_playlists_with_ops(&mount, &m3u_dir, &mut opts, &stage_fail).is_err());
        assert_eq!(fs::read(&upd_path).unwrap(), orig_upd);
        assert_eq!(fs::read(&prune_path).unwrap(), orig_prune);
        assert!(!create_path.exists());
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 3. Fail mid-sync while renaming newly created LISTN -> already-applied update rolls back.
        let create_rename_fail = FailingSortRenameOps {
            sort_target: create_path.clone(),
            fail_stage_sort: false,
        };
        assert!(sync_playlists_with_ops(&mount, &m3u_dir, &mut opts, &create_rename_fail).is_err());
        assert_eq!(fs::read(&upd_path).unwrap(), orig_upd);
        assert_eq!(fs::read(&prune_path).unwrap(), orig_prune);
        assert!(!create_path.exists());
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // 4. Retry with working filesystem succeeds cleanly.
        let outcome = sync_playlists(&mount, &m3u_dir, &mut opts).expect("retry sync");
        assert_eq!(outcome.created.len(), 1);
        assert_eq!(outcome.updated.len(), 1);
        assert_eq!(outcome.pruned.len(), 1);
        assert!(create_path.exists());
        assert!(!prune_path.exists());
        assert!(verify_mount(&mount).ok);

        let _ = fs::remove_dir_all(&mount);
        let _ = fs::remove_dir_all(&m3u_dir);
    }

    #[test]
    fn concurrent_writer_waits_for_lock_instead_of_observing_parked_playlist() {
        let mount = make_temp_mount("overlap-parked");
        let _db = write_minimal_memdb(&mount, &[10, 20]);
        let list_path = list_file_path(&mount, USER_MIN_ID);
        let sort_file = sort_path(&mount);

        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[10], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        // Simulate writer 1 holding the mount lock midway through parking LISTN_1048834.
        let lock = VolumeWriteLock::acquire(&mount).expect("acquire lock");
        let parked = recovery_sibling_path(&list_path).unwrap();
        fs::rename(&list_path, &parked).unwrap();
        assert!(!list_path.exists());

        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mount_clone = mount.clone();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut opts = SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            };
            let res = set_playlist(&mount_clone, "Second", &[20], &mut opts);
            done_tx.send(res).unwrap();
        });

        started_rx.recv().unwrap();
        // Writer 2 must block waiting for the mount lock rather than failing early on parked file.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "second writer should wait on mount lock instead of failing early during parked window"
        );

        // Writer 1 completes its update and releases the lock.
        let updated_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[10, 20], 0x31)
            .encode()
            .unwrap();
        fs::write(&list_path, updated_list).unwrap();
        fs::remove_file(&parked).unwrap();
        drop(lock);

        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second writer finishes")
            .expect("second writer succeeds once lock releases");
        assert!(outcome.created);
        assert_eq!(outcome.name, "Second");
        handle.join().unwrap();

        assert!(verify_mount(&mount).ok);
        let _ = fs::remove_dir_all(&mount);
    }

    #[test]
    #[ignore = "child process helper invoked by fallback_host_lock_serializes_across_processes"]
    fn fallback_lock_child_probe() {
        let Some(target) = env::var_os("LTOS_TEST_FALLBACK_LOCK_TARGET") else {
            return;
        };
        let target_path = PathBuf::from(target);
        let ready_path = PathBuf::from(
            env::var_os("LTOS_TEST_FALLBACK_LOCK_READY")
                .expect("LTOS_TEST_FALLBACK_LOCK_READY set"),
        );

        let lock_path =
            ensure_fallback_lock_path(&target_path).expect("resolve fallback lock path");
        assert_eq!(
            lock_path.file_name().and_then(|n| n.to_str()),
            Some(LOCK_FILE_NAME)
        );
        let probe = open_verified_lock_file(&lock_path).expect("open fallback lock file");
        assert!(
            matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock)),
            "child with distinct cache/temp/system env must contend on the same fallback OS lock"
        );
        drop(probe);

        fs::write(&ready_path, b"contended").expect("signal parent");

        let acquired =
            acquire_fallback_host_lock(&target_path).expect("acquire fallback lock after parent");
        acquired.unlock().expect("unlock fallback lock");
    }

    #[test]
    fn fallback_host_lock_serializes_across_processes_independently_of_env() {
        let mount = make_temp_mount("fallback-lock-mount");
        let env_dir = make_temp_mount("fallback-lock-child-env");
        let ready_file = env_dir.join("ready");
        let pdir = playlist_dir(&mount);
        let canonical = fs::canonicalize(&pdir).unwrap();
        let resolved_lock_path = ensure_fallback_lock_path(&canonical).unwrap();
        assert_eq!(
            resolved_lock_path.file_name().and_then(|n| n.to_str()),
            Some(LOCK_FILE_NAME),
            "fallback lock file must use basename {LOCK_FILE_NAME}"
        );

        let lock_file = acquire_fallback_host_lock(&canonical).unwrap();
        assert_eq!(
            fs::read_dir(&pdir).unwrap().count(),
            0,
            "fallback lock must not create any file inside <mount>/Playlist"
        );

        let exe = env::current_exe().expect("current test binary");
        let mut child = std::process::Command::new(exe)
            .env("HOME", env_dir.join("home_b"))
            .env("XDG_CACHE_HOME", env_dir.join("xdg_b"))
            .env("LOCALAPPDATA", env_dir.join("localappdata_b"))
            .env("APPDATA", env_dir.join("appdata_b"))
            .env("USERPROFILE", env_dir.join("profile_b"))
            .env("ProgramData", env_dir.join("programdata_b"))
            .env("ALLUSERSPROFILE", env_dir.join("allusers_b"))
            .env("TMPDIR", env_dir.join("tmp_b"))
            .env("TEMP", env_dir.join("tmp_b"))
            .env("TMP", env_dir.join("tmp_b"))
            .env("LTOS_TEST_FALLBACK_LOCK_TARGET", &canonical)
            .env("LTOS_TEST_FALLBACK_LOCK_READY", &ready_file)
            .args([
                "--exact",
                "store::tests::fallback_lock_child_probe",
                "--ignored",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn fallback lock child probe");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready_file.exists() {
            if let Some(status) = child.try_wait().expect("poll child") {
                let output = child.wait_with_output().expect("child output");
                panic!(
                    "child exited prematurely with {status}: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for child fallback lock probe"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // Give the child a moment to enter the blocking lock call, then verify it is still blocked.
        thread::sleep(Duration::from_millis(40));
        assert!(
            child.try_wait().expect("check child blocked").is_none(),
            "child must remain blocked while parent holds fallback OS lock"
        );

        lock_file.unlock().unwrap();
        drop(lock_file);

        let output = child.wait_with_output().expect("wait child");
        assert!(
            output.status.success(),
            "child probe failed with {}: stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_dir(&pdir).unwrap().count(),
            0,
            "fallback lock must never write to <mount>/Playlist"
        );

        let _ = fs::remove_file(&resolved_lock_path);
        if let Some(parent) = resolved_lock_path.parent() {
            let _ = fs::remove_dir(parent);
        }
        let _ = fs::remove_dir_all(&mount);
        let _ = fs::remove_dir_all(&env_dir);
    }

    #[cfg(unix)]
    #[test]
    fn fallback_host_lock_rejects_symlinks_and_non_regular_files() {
        use std::os::unix::fs::symlink;

        let mount = make_temp_mount("fallback-lock-symlink");
        let decoy = make_temp_mount("fallback-lock-decoy");
        let pdir = playlist_dir(&mount);
        let canonical = fs::canonicalize(&pdir).unwrap();
        let bucket = fallback_lock_bucket_dir(&canonical).unwrap();
        let lock_path = bucket.join(LOCK_FILE_NAME);

        // 1. Symlink as parent bucket directory must be rejected.
        let _ = fs::remove_dir_all(&bucket);
        symlink(&decoy, &bucket).unwrap();
        assert!(acquire_fallback_host_lock(&canonical).is_err());
        assert!(!decoy.join(LOCK_FILE_NAME).exists());
        fs::remove_file(&bucket).unwrap();

        // 2. Regular file at parent bucket directory path must be rejected.
        fs::write(&bucket, b"not-a-dir").unwrap();
        assert!(acquire_fallback_host_lock(&canonical).is_err());
        fs::remove_file(&bucket).unwrap();

        // 3. Dangling symlink at `.ltos-playlist.lock` must be rejected WITHOUT creating target.
        fs::create_dir(&bucket).unwrap();
        let dangling_target = decoy.join("must-not-be-created");
        symlink(&dangling_target, &lock_path).unwrap();
        assert!(acquire_fallback_host_lock(&canonical).is_err());
        assert!(
            !dangling_target.exists(),
            "dangling symlink target must not be created"
        );
        fs::remove_file(&lock_path).unwrap();

        // 4. Live symlink at `.ltos-playlist.lock` must be rejected.
        let live_target = decoy.join("existing-file");
        fs::write(&live_target, b"keep-intact").unwrap();
        symlink(&live_target, &lock_path).unwrap();
        assert!(acquire_fallback_host_lock(&canonical).is_err());
        assert_eq!(fs::read(&live_target).unwrap(), b"keep-intact");
        fs::remove_file(&lock_path).unwrap();

        // 5. Directory at `.ltos-playlist.lock` must be rejected.
        fs::create_dir(&lock_path).unwrap();
        assert!(acquire_fallback_host_lock(&canonical).is_err());
        fs::remove_dir(&lock_path).unwrap();

        // 6. Clean bucket succeeds and never touches <mount>/Playlist.
        let lock_file = acquire_fallback_host_lock(&canonical).unwrap();
        assert_eq!(fs::read_dir(&pdir).unwrap().count(), 0);
        lock_file.unlock().unwrap();

        let _ = fs::remove_file(&lock_path);
        let _ = fs::remove_dir(&bucket);
        let _ = fs::remove_dir_all(&mount);
        let _ = fs::remove_dir_all(&decoy);
    }

    #[test]
    fn locked_write_reloads_live_memdb_on_removal_and_remapping() {
        // 1. MemDB removed while writer is waiting on lock -> fails cleanly with zero writes.
        let mount_rm = make_temp_mount("live-memdb-removed");
        let _db = write_named_memdb(&mount_rm, &[(1001, "song.flac")]);
        let list_path = list_file_path(&mount_rm, USER_MIN_ID);
        let sort_file = sort_path(&mount_rm);
        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[1001], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        let lock = VolumeWriteLock::acquire(&mount_rm).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let mount_rm_clone = mount_rm.clone();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut opts = SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            };
            set_playlist(&mount_rm_clone, "AfterRemoval", &[1001], &mut opts)
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(40));
        fs::remove_file(memdb_path(&mount_rm)).unwrap();
        drop(lock);

        let err = handle.join().unwrap().unwrap_err();
        assert!(matches!(err, Error::PreflightFailed { .. }));
        assert!(!list_file_path(&mount_rm, USER_MIN_ID + 1).exists());
        assert_eq!(fs::read(&list_path).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        let _ = fs::remove_dir_all(&mount_rm);

        // 2. MemDB replaced while `set_playlist_from_m3u` & `sync_playlists` wait on lock,
        //    remapping `song.flac` from ID 1001 -> ID 2001.
        let mount_remap = make_temp_mount("live-memdb-remap");
        let m3u_dir = make_temp_mount("live-memdb-remap-m3u");
        let _db = write_named_memdb(&mount_remap, &[(1001, "song.flac")]);
        let sort_remap = sort_path(&mount_remap);
        fs::write(&sort_remap, HeatFile::new_sort(&[]).encode().unwrap()).unwrap();
        let m3u_file = m3u_dir.join("Remapped.m3u");
        fs::write(&m3u_file, "song.flac\n").unwrap();

        let lock = VolumeWriteLock::acquire(&mount_remap).unwrap();
        let (tx1, rx1) = mpsc::channel();
        let m_clone = mount_remap.clone();
        let f_clone = m3u_file.clone();
        let h_m3u = thread::spawn(move || {
            tx1.send(()).unwrap();
            let mut opts = SetOptions {
                placement: SortPlacement::Top,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            };
            set_playlist_from_m3u(&m_clone, "FromM3uRemapped", &f_clone, &mut opts)
        });
        rx1.recv().unwrap();
        thread::sleep(Duration::from_millis(40));
        // Replace MemDB while holding lock: song.flac is now ID 2001 (1001 no longer exists).
        let _new_db = write_named_memdb(&mount_remap, &[(2001, "song.flac")]);
        drop(lock);

        let set_outcome = h_m3u.join().unwrap().expect("set_playlist_from_m3u remaps");
        let detail =
            show_playlist(&mount_remap, &format!("id:{}", set_outcome.playlist_id)).unwrap();
        assert_eq!(
            detail.tracks.iter().map(|t| t.track_id).collect::<Vec<_>>(),
            vec![2001]
        );

        // Now verify `sync_playlists` also resolves against a newly replaced MemDB (2001 -> 3001).
        let lock2 = VolumeWriteLock::acquire(&mount_remap).unwrap();
        let (tx2, rx2) = mpsc::channel();
        let m_clone2 = mount_remap.clone();
        let d_clone2 = m3u_dir.clone();
        let h_sync = thread::spawn(move || {
            tx2.send(()).unwrap();
            let mut opts = SyncOptions {
                prune: false,
                dry_run: false,
                no_backup: true,
                force: false,
                backup_root: None,
                on_backup: None,
            };
            sync_playlists(&m_clone2, &d_clone2, &mut opts)
        });
        rx2.recv().unwrap();
        thread::sleep(Duration::from_millis(40));
        // Update MemDB AND existing FromM3uRemapped to ID 3001 so preflight passes against new DB.
        let _new_db2 = write_named_memdb(&mount_remap, &[(3001, "song.flac")]);
        let updated_existing = HeatFile::new_playlist(
            set_outcome.playlist_id,
            "FromM3uRemapped".to_owned(),
            &[3001],
            0x31,
        )
        .encode()
        .unwrap();
        fs::write(
            list_file_path(&mount_remap, set_outcome.playlist_id),
            updated_existing,
        )
        .unwrap();
        drop(lock2);

        let sync_outcome = h_sync.join().unwrap().expect("sync_playlists remaps");
        assert_eq!(sync_outcome.created.len(), 1);
        let synced_detail = show_playlist(&mount_remap, "Remapped").unwrap();
        assert_eq!(
            synced_detail
                .tracks
                .iter()
                .map(|t| t.track_id)
                .collect::<Vec<_>>(),
            vec![3001]
        );

        // Stale ID 1001 fails validation against current MemDB with zero writes.
        let stale_err = set_playlist(
            &mount_remap,
            "StaleId",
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
        assert!(matches!(stale_err, Error::MissingTracks(ids) if ids == vec![1001]));

        let _ = fs::remove_dir_all(&mount_remap);
        let _ = fs::remove_dir_all(&m3u_dir);
    }

    struct FailingSortAndRollbackOps {
        sort_target: PathBuf,
        list_target: PathBuf,
    }

    impl PublishOps for FailingSortAndRollbackOps {
        fn stage(&self, target: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
            RealPublishOps.stage(target, bytes)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if to == self.sort_target {
                return Err(io::Error::other(
                    "simulated media disconnect on sort rename",
                ));
            }
            if to == self.list_target
                && from
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(RECOVERY_FILE_PREFIX))
            {
                return Err(io::Error::new(
                    io::ErrorKind::ReadOnlyFilesystem,
                    "simulated read-only filesystem during rollback rename",
                ));
            }
            RealPublishOps.rename(from, to)
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            if path == self.list_target {
                return Err(io::Error::new(
                    io::ErrorKind::ReadOnlyFilesystem,
                    "simulated read-only filesystem during rollback remove",
                ));
            }
            RealPublishOps.remove(path)
        }
    }

    #[test]
    fn rollback_failure_reports_both_errors_and_preserves_recovery_file() {
        let mount = make_temp_mount("rollback-failure");
        let backup_root = make_temp_mount("rollback-failure-backups");
        let list_path = list_file_path(&mount, USER_MIN_ID);
        let sort_file = sort_path(&mount);

        let orig_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[10, 20], 0x31)
            .encode()
            .unwrap();
        let orig_sort = HeatFile::new_sort(&[USER_MIN_ID]).encode().unwrap();
        fs::write(&list_path, &orig_list).unwrap();
        fs::write(&sort_file, &orig_sort).unwrap();

        let double_fail = FailingSortAndRollbackOps {
            sort_target: sort_file.clone(),
            list_target: list_path.clone(),
        };

        // 1. Delete fails on sort rename AND rollback rename -> reports both errors & preserves recovery file.
        let empty_sort = HeatFile::new_sort(&[]).encode().unwrap();
        let del_err =
            publish_delete_files(&double_fail, &list_path, Some((&sort_file, &empty_sort)))
                .unwrap_err();
        let first_recovery = match &del_err {
            Error::RollbackFailed {
                primary_path,
                primary_error,
                target_path,
                rollback_error,
                recovery_path: Some(rec),
            } => {
                assert_eq!(primary_path, &sort_file);
                assert!(primary_error.contains("media disconnect"));
                assert_eq!(target_path, &list_path);
                assert!(rollback_error.contains("read-only"));
                let rec_name = rec.file_name().unwrap().to_str().unwrap();
                assert!(
                    rec_name.starts_with(RECOVERY_FILE_PREFIX),
                    "recovery filename should use .ltos-recovery- prefix: {rec_name}"
                );
                assert!(
                    rec_name.contains(&format!("LISTN_{USER_MIN_ID}")),
                    "recovery filename should contain playlist ID: {rec_name}"
                );
                rec.clone()
            }
            other => panic!("expected RollbackFailed with recovery_path, got {other:?}"),
        };
        assert_eq!(fs::read(&first_recovery).unwrap(), orig_list);
        assert_eq!(fs::read(&sort_file).unwrap(), orig_sort);
        assert_no_temp_files(&playlist_dir(&mount));

        // Subsequent backup preserves the stranded recovery file.
        let backup_dir = backup_playlist_dir(&mount, Some(&backup_root)).unwrap();
        let backed_up_recovery = backup_dir
            .join("Playlist")
            .join(first_recovery.file_name().unwrap());
        assert_eq!(fs::read(&backed_up_recovery).unwrap(), orig_list);

        // 2. A second update rollback failure for the same playlist ID must NOT overwrite the earlier recovery file.
        let orig_list_v2 = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[99], 0x31)
            .encode()
            .unwrap();
        let new_list = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[30], 0x31)
            .encode()
            .unwrap();
        fs::write(&list_path, &orig_list_v2).unwrap();

        let upd_err = publish_set_files(
            &double_fail,
            &list_path,
            &new_list,
            true,
            &sort_file,
            &empty_sort,
        )
        .unwrap_err();
        let second_recovery = match &upd_err {
            Error::RollbackFailed {
                recovery_path: Some(rec),
                ..
            } => rec.clone(),
            other => panic!("expected RollbackFailed with recovery_path, got {other:?}"),
        };
        assert_ne!(second_recovery, first_recovery);
        assert_eq!(fs::read(&first_recovery).unwrap(), orig_list);
        assert_eq!(fs::read(&second_recovery).unwrap(), orig_list_v2);

        // 3. Create rollback failure (remove newly created LISTN fails) reports both errors cleanly.
        let new_id_path = list_file_path(&mount, USER_MIN_ID + 1);
        let create_fail = FailingSortAndRollbackOps {
            sort_target: sort_file.clone(),
            list_target: new_id_path.clone(),
        };
        let create_err = publish_set_files(
            &create_fail,
            &new_id_path,
            &new_list,
            false,
            &sort_file,
            &empty_sort,
        )
        .unwrap_err();
        match create_err {
            Error::RollbackFailed {
                primary_error,
                target_path,
                rollback_error,
                recovery_path: None,
                ..
            } => {
                assert!(primary_error.contains("media disconnect"));
                assert_eq!(target_path, new_id_path);
                assert!(rollback_error.contains("read-only"));
            }
            other => panic!("expected RollbackFailed without recovery_path, got {other:?}"),
        }

        // 4. Sync rollback failure preserves recovery file and reports both errors.
        let orig_list_v3 = HeatFile::new_playlist(USER_MIN_ID, "MIX_A".to_owned(), &[55], 0x31)
            .encode()
            .unwrap();
        fs::write(&list_path, &orig_list_v3).unwrap();
        let sync_err = publish_sync_files(
            &double_fail,
            &[],
            &[(list_path.clone(), new_list)],
            &[],
            Some((&sort_file, &empty_sort)),
        )
        .unwrap_err();
        match &sync_err {
            Error::RollbackFailed {
                primary_path,
                primary_error,
                target_path,
                rollback_error,
                recovery_path: Some(rec),
            } => {
                assert_eq!(primary_path, &sort_file);
                assert!(primary_error.contains("media disconnect"));
                assert_eq!(target_path, &list_path);
                assert!(rollback_error.contains("read-only"));
                assert_eq!(fs::read(rec).unwrap(), orig_list_v3);
            }
            other => panic!("expected sync RollbackFailed with recovery_path, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&mount);
        let _ = fs::remove_dir_all(&backup_root);
    }
}
