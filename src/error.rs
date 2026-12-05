use std::fmt;
use std::path::PathBuf;

use crate::store::PreflightReport;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io {
        path: Option<PathBuf>,
        source: std::io::Error,
    },
    MountResolution(String),
    PreflightFailed {
        report: Box<PreflightReport>,
        write_aborted: bool,
    },
    SyncValidationFailed(Vec<String>),
    InvalidHeat(String),
    InvalidName(String),
    InvalidMemDb(String),
    SystemPlaylistRefused {
        id: u32,
        name: String,
    },
    PlaylistNotFound(String),
    AmbiguousPlaylist {
        query: String,
        matches: Vec<(u32, String)>,
    },
    DuplicatePlaylistName {
        name: String,
        ids: Vec<u32>,
    },
    RollbackFailed {
        primary_path: PathBuf,
        primary_error: String,
        target_path: PathBuf,
        rollback_error: String,
        recovery_path: Option<PathBuf>,
    },
    MissingTracks(Vec<u32>),
    UnmatchedM3uPaths {
        file: PathBuf,
        unmatched: Vec<(usize, String)>,
    },
    EmptyM3u(PathBuf),
    InvalidInput(String),
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                path: Some(path),
                source,
            } => write!(f, "{}: {source}", path.display()),
            Self::Io { path: None, source } => write!(f, "{source}"),
            Self::MountResolution(msg) => write!(f, "{msg}"),
            Self::PreflightFailed {
                report,
                write_aborted,
            } => {
                if *write_aborted {
                    write!(
                        f,
                        "preflight verification failed with {} issue(s)",
                        report.issues.len()
                    )?;
                    if !report.detected_models.is_empty() {
                        write!(
                            f,
                            " (detected SYSTEM/ models: {})",
                            report.detected_models.join(", ")
                        )?;
                    }
                    writeln!(f, "; aborting with zero writes:")?;
                    for issue in &report.issues {
                        writeln!(f, "  - {issue}")?;
                    }
                    write!(
                        f,
                        "run `ltos-playlist check` for details, or pass --force only if recovering a pre-existing broken playlist"
                    )
                } else {
                    write!(
                        f,
                        "preflight check failed with {} issue(s)",
                        report.issues.len()
                    )?;
                    if !report.detected_models.is_empty() {
                        write!(
                            f,
                            " (detected SYSTEM/ models: {})",
                            report.detected_models.join(", ")
                        )?;
                    }
                    Ok(())
                }
            }
            Self::SyncValidationFailed(errors) => {
                writeln!(
                    f,
                    "sync validation failed with {} error(s); aborting with zero writes:",
                    errors.len()
                )?;
                for (i, err) in errors.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    write!(f, "  - {}", err.trim_end())?;
                }
                Ok(())
            }
            Self::InvalidHeat(msg) => write!(f, "invalid HEAT file: {msg}"),
            Self::InvalidName(msg) => write!(f, "invalid playlist name: {msg}"),
            Self::InvalidMemDb(msg) => write!(f, "invalid MemDB: {msg}"),
            Self::SystemPlaylistRefused { id, name } => write!(
                f,
                "refusing to modify or delete system playlist {name:?} (ID {id} / 0x{id:06x}; IDs <= 0x100101 are protected)"
            ),
            Self::PlaylistNotFound(query) => write!(f, "playlist not found: {query:?}"),
            Self::AmbiguousPlaylist { query, matches } => {
                write!(f, "ambiguous playlist {query:?}; matches: ")?;
                for (i, (id, name)) in matches.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{name:?} (id:{id})")?;
                }
                write!(f, "; specify an explicit id:<ID> or name:<NAME> selector")
            }
            Self::DuplicatePlaylistName { name, ids } => {
                write!(f, "multiple existing playlists are named {name:?} (IDs: ")?;
                for (i, id) in ids.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{id}")?;
                }
                write!(
                    f,
                    "); remove duplicates with `ltos-playlist delete id:<ID>` before updating by name"
                )
            }
            Self::RollbackFailed {
                primary_path,
                primary_error,
                target_path,
                rollback_error,
                recovery_path,
            } => {
                write!(
                    f,
                    "{}: {primary_error}; rollback of {} also failed ({rollback_error})",
                    primary_path.display(),
                    target_path.display()
                )?;
                if let Some(recovery) = recovery_path {
                    write!(f, "; original file preserved at {}", recovery.display())?;
                }
                Ok(())
            }
            Self::MissingTracks(ids) => {
                write!(f, "track ID(s) not found in MemDB: ")?;
                for (i, id) in ids.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{id}")?;
                }
                Ok(())
            }
            Self::UnmatchedM3uPaths { file, unmatched } => {
                writeln!(
                    f,
                    "aborting: {} path(s) in {} did not match any track in MemDB:",
                    unmatched.len(),
                    file.display()
                )?;
                for (line, text) in unmatched {
                    writeln!(f, "  line {line}: {text}")?;
                }
                Ok(())
            }
            Self::EmptyM3u(file) => {
                write!(f, "M3U file contains no track entries: {}", file.display())
            }
            Self::InvalidInput(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }
}
