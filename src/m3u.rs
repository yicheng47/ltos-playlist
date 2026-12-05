use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::error::{Error, Result};
use crate::memdb::MemDb;

pub struct M3uResolver<'a> {
    exact_index: HashMap<&'a str, u32>,
    lower_index: HashMap<String, u32>,
    mount_prefixes: Vec<MountPrefix>,
}

impl<'a> M3uResolver<'a> {
    pub fn new(mount: &Path, db: &'a MemDb) -> Self {
        let mut exact_index: HashMap<&'a str, u32> = HashMap::with_capacity(db.len());
        let mut lower_index: HashMap<String, u32> = HashMap::with_capacity(db.len());
        for track in db.tracks() {
            exact_index.entry(track.path.as_str()).or_insert(track.id);
            lower_index
                .entry(track.path.to_lowercase())
                .or_insert(track.id);
        }

        let mount_prefixes = collect_mount_prefixes(mount);
        Self {
            exact_index,
            lower_index,
            mount_prefixes,
        }
    }

    pub fn resolve_file(&self, m3u_path: &Path) -> Result<Vec<u32>> {
        let contents =
            fs::read_to_string(m3u_path).map_err(|source| Error::io(m3u_path, source))?;
        self.resolve_str(&contents, m3u_path)
    }

    pub fn resolve_str(&self, contents: &str, m3u_path: &Path) -> Result<Vec<u32>> {
        let mut matched_ids = Vec::new();
        let mut unmatched = Vec::new();

        let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
        for (idx, raw_line) in contents.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let normalized = normalize_m3u_path(trimmed, &self.mount_prefixes);
            let found = self
                .exact_index
                .get(normalized.as_str())
                .copied()
                .or_else(|| self.lower_index.get(&normalized.to_lowercase()).copied());

            match found {
                Some(tid) => matched_ids.push(tid),
                None => unmatched.push((idx + 1, trimmed.to_owned())),
            }
        }

        if !unmatched.is_empty() {
            return Err(Error::UnmatchedM3uPaths {
                file: m3u_path.to_path_buf(),
                unmatched,
            });
        }
        if matched_ids.is_empty() {
            return Err(Error::EmptyM3u(m3u_path.to_path_buf()));
        }
        Ok(matched_ids)
    }
}

pub fn resolve_m3u_file(m3u_path: &Path, mount: &Path, db: &MemDb) -> Result<Vec<u32>> {
    M3uResolver::new(mount, db).resolve_file(m3u_path)
}

pub fn resolve_m3u_str(
    contents: &str,
    m3u_path: &Path,
    mount: &Path,
    db: &MemDb,
) -> Result<Vec<u32>> {
    M3uResolver::new(mount, db).resolve_str(contents, m3u_path)
}

struct MountPrefix {
    leading_slash: bool,
    segments_lower: Vec<String>,
}

fn collect_mount_prefixes(mount: &Path) -> Vec<MountPrefix> {
    let mut raw_paths = Vec::new();
    raw_paths.push(mount.to_path_buf());
    if let Ok(canon) = fs::canonicalize(mount)
        && canon != mount
    {
        raw_paths.push(canon);
    }

    let mut prefixes = Vec::new();
    for path in raw_paths {
        let s = path.to_string_lossy().replace('\\', "/");
        let leading_slash = s.starts_with('/');
        let segments_lower: Vec<String> = s
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .map(str::to_lowercase)
            .collect();
        if !segments_lower.is_empty() {
            prefixes.push(MountPrefix {
                leading_slash,
                segments_lower,
            });
        }
    }
    prefixes
}

fn normalize_m3u_path(raw: &str, mount_prefixes: &[MountPrefix]) -> String {
    let slash_norm = raw.replace('\\', "/");
    let leading_slash = slash_norm.starts_with('/');
    let mut segments: Vec<&str> = slash_norm
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();

    let mut stripped_mount = false;
    for prefix in mount_prefixes {
        if prefix.leading_slash == leading_slash
            && segments.len() >= prefix.segments_lower.len()
            && segments
                .iter()
                .zip(prefix.segments_lower.iter())
                .all(|(seg, p)| seg.to_lowercase() == *p)
        {
            segments.drain(..prefix.segments_lower.len());
            stripped_mount = true;
            break;
        }
    }

    // Strip LTOS device mount prefix if present (e.g. `/dev/rd0/music/...`).
    if !stripped_mount
        && leading_slash
        && segments.len() >= 2
        && segments[0].eq_ignore_ascii_case("dev")
        && segments[1].to_ascii_lowercase().starts_with("rd")
    {
        segments.drain(..2);
    }

    segments.join("/")
}
