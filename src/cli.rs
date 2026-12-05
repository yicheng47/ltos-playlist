use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Args, Parser, Subcommand};
use serde::Serialize;

use crate::error::{Error, Result};
use crate::store::{
    DeleteOptions, SetOptions, SortPlacement, SyncOptions, delete_playlist, list_playlists,
    load_memdb, resolve_mount, set_playlist, set_playlist_from_m3u, show_playlist, sync_playlists,
    verify_mount,
};

#[derive(Debug, Parser)]
#[command(
    name = "ltos-playlist",
    version,
    about = "Compile and sync standard .m3u playlists to native Lotoo LTOS DAP playlists"
)]
pub struct Cli {
    /// Mounted Lotoo LTOS volume root (auto-detected on macOS when omitted)
    #[arg(long, global = true, env = "LTOS_MOUNT", value_name = "PATH")]
    pub mount: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Verify PlayListN_Sort, all LISTN_* HEAT CRCs, and user track references against MemDB (read-only)
    Check {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// List or search tracks indexed in MEDIA_SYSTEM/MemDB
    Tracks {
        /// Case-insensitive substring filter across track fields
        #[arg(long, value_name = "QUERY")]
        search: Option<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// List playlists in PlayListN_Sort order (plus any orphan LISTN_* files)
    List {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show playlist metadata and resolved tracks from MemDB
    Show {
        /// Playlist name, numeric ID, or explicit selector (`id:<ID>` / `name:<NAME>`)
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Create or update a user playlist by name
    Set(SetArgs),
    /// Sync a directory of .m3u/.m3u8 files to native LTOS playlists
    Sync(SyncArgs),
    /// Delete a user playlist
    Delete {
        /// Playlist name, numeric ID, or explicit selector (`id:<ID>` / `name:<NAME>`)
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
        /// Preview changes without backing up or writing
        #[arg(long)]
        dry_run: bool,
        /// Skip backing up <mount>/Playlist/ before deleting
        #[arg(long)]
        no_backup: bool,
        /// Bypass preflight verification (use only when recovering a pre-existing broken playlist)
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .multiple(false)
        .args(["ids", "from_m3u"]),
))]
pub struct SetArgs {
    /// Playlist display name
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Comma-separated or repeatable MemDB track IDs
    #[arg(long, value_name = "ID,ID,...", value_delimiter = ',')]
    pub ids: Option<Vec<u32>>,
    /// Path to an .m3u/.m3u8 file to resolve against MemDB
    #[arg(long, value_name = "PATH")]
    pub from_m3u: Option<PathBuf>,
    /// Place playlist at the top of PlayListN_Sort
    #[arg(long, conflicts_with = "bottom")]
    pub top: bool,
    /// Place playlist at the bottom of PlayListN_Sort
    #[arg(long, conflicts_with = "top")]
    pub bottom: bool,
    /// Preview changes without backing up or writing
    #[arg(long)]
    pub dry_run: bool,
    /// Skip backing up <mount>/Playlist/ before writing
    #[arg(long)]
    pub no_backup: bool,
    /// Bypass preflight verification (use only when recovering a pre-existing broken playlist)
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Directory containing .m3u/.m3u8 files (non-recursive; filename stem becomes playlist name)
    #[arg(value_name = "M3U_DIR")]
    pub m3u_dir: PathBuf,
    /// Delete existing user playlists absent from M3U_DIR (system playlists are never deleted)
    #[arg(long)]
    pub prune: bool,
    /// Preview changes without backing up or writing
    #[arg(long)]
    pub dry_run: bool,
    /// Skip backing up <mount>/Playlist/ before writing
    #[arg(long)]
    pub no_backup: bool,
    /// Bypass preflight verification (use only when recovering a pre-existing broken playlist)
    #[arg(long)]
    pub force: bool,
}

pub fn run(cli: Cli, out: &mut impl Write) -> Result<()> {
    run_with_backup_root(cli, out, None)
}

pub fn run_with_backup_root(
    cli: Cli,
    out: &mut impl Write,
    backup_root: Option<&Path>,
) -> Result<()> {
    let mount = resolve_mount(cli.mount.as_deref())?;

    match cli.command {
        Command::Check { json } => {
            let report = verify_mount(&mount);
            if json {
                write_json_pretty(out, &report)?;
            } else {
                writeln!(out, "Mount:          {}", report.mount.display())?;
                if !report.detected_models.is_empty() {
                    writeln!(out, "SYSTEM/ models: {}", report.detected_models.join(", "))?;
                }
                let memdb_status = if report.memdb.valid {
                    format!("ok ({} track(s))", report.memdb.track_count)
                } else if !report.memdb.exists {
                    "missing".to_owned()
                } else {
                    match &report.memdb.error {
                        Some(err) => format!("INVALID ({err})"),
                        None => "INVALID".to_owned(),
                    }
                };
                writeln!(out, "MemDB:          {memdb_status}")?;

                let sort_status = if !report.sort_file.exists {
                    "missing".to_owned()
                } else if report.sort_file.valid {
                    format!(
                        "ok ({} entries, CRC-32 valid)",
                        report.sort_file.entry_count
                    )
                } else {
                    match &report.sort_file.error {
                        Some(err) => format!("INVALID ({err})"),
                        None => "INVALID".to_owned(),
                    }
                };
                writeln!(out, "PlayListN_Sort: {sort_status}")?;

                let total_lists = report.playlists.iter().filter(|p| !p.missing_file).count();
                let user_lists = report
                    .playlists
                    .iter()
                    .filter(|p| !p.missing_file && !p.is_system)
                    .count();
                let sys_lists = total_lists.saturating_sub(user_lists);
                let user_tracks: usize = report
                    .playlists
                    .iter()
                    .filter(|p| !p.missing_file && !p.is_system)
                    .map(|p| p.track_count)
                    .sum();
                let invalid_note = if report.invalid_list_files.is_empty() {
                    String::new()
                } else {
                    format!("; {} invalid filename(s)", report.invalid_list_files.len())
                };
                writeln!(
                    out,
                    "LISTN_* files:  {total_lists} checked ({user_lists} user, {sys_lists} system; {user_tracks} user track ref(s){invalid_note})"
                )?;

                if report.ok {
                    writeln!(out, "Status:         ok (preflight check passed)")?;
                } else {
                    writeln!(
                        out,
                        "Status:         FAILED ({} issue(s))",
                        report.issues.len()
                    )?;
                    for issue in &report.issues {
                        writeln!(out, "  - {issue}")?;
                    }
                }
            }

            if !report.ok {
                return Err(Error::PreflightFailed {
                    report: Box::new(report),
                    write_aborted: false,
                });
            }
            Ok(())
        }
        Command::Tracks { search, json } => {
            let db = load_memdb(&mount)?;
            let tracks: Vec<_> = match search.as_deref() {
                Some(q) => db.search(q),
                None => db.tracks().collect(),
            };
            if json {
                write_json_pretty(out, &tracks)?;
            } else if tracks.is_empty() {
                writeln!(out, "No tracks found.")?;
            } else {
                for t in tracks {
                    let artist = if t.artist.is_empty() {
                        "<unknown artist>"
                    } else {
                        &t.artist
                    };
                    let title = if t.title.is_empty() {
                        &t.filename
                    } else {
                        &t.title
                    };
                    if t.album.is_empty() {
                        writeln!(out, "{}  {artist} - {title}  ({})", t.id, t.path)?;
                    } else {
                        writeln!(
                            out,
                            "{}  {artist} - {title}  [{}]  ({})",
                            t.id, t.album, t.path
                        )?;
                    }
                }
            }
            Ok(())
        }
        Command::List { json } => {
            let report = list_playlists(&mount)?;
            if json {
                write_json_pretty(out, &report)?;
            } else {
                let sort_status = if !report.sort_file.exists {
                    "missing".to_owned()
                } else if report.sort_file.valid {
                    format!("ok ({} entries)", report.sort_file.entry_count)
                } else {
                    match &report.sort_file.error {
                        Some(err) => format!("INVALID ({err})"),
                        None => "INVALID CRC-32".to_owned(),
                    }
                };
                writeln!(out, "PlayListN_Sort: {sort_status}")?;
                if report.playlists.is_empty() {
                    writeln!(out, "No playlists found.")?;
                } else {
                    writeln!(
                        out,
                        "{:<4} {:<8} {:<6} {:>6}  {:<7} NAME",
                        "POS", "ID", "KIND", "TRACKS", "CRC"
                    )?;
                    let mut sort_pos = 0usize;
                    for pl in &report.playlists {
                        let pos_label = if pl.orphan {
                            "-".to_owned()
                        } else {
                            sort_pos += 1;
                            sort_pos.to_string()
                        };
                        let kind = if pl.is_system { "system" } else { "user" };
                        let crc = if pl.missing_file {
                            "missing"
                        } else if pl.crc_valid {
                            "ok"
                        } else {
                            "INVALID"
                        };
                        let mut tags = Vec::new();
                        if pl.orphan {
                            tags.push("orphan");
                        }
                        if pl.missing_file {
                            tags.push("missing");
                        }
                        let suffix = if tags.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", tags.join(", "))
                        };
                        let err_note = match &pl.error {
                            Some(err) if !pl.missing_file => format!(" ({err})"),
                            _ => String::new(),
                        };
                        writeln!(
                            out,
                            "{:<4} {:<8} {:<6} {:>6}  {:<7} {}{suffix}{err_note}",
                            pos_label, pl.id, kind, pl.track_count, crc, pl.name
                        )?;
                    }
                }
                if !report.invalid_list_files.is_empty() {
                    writeln!(
                        out,
                        "Warning: {} invalid LISTN_* filename(s) found:",
                        report.invalid_list_files.len()
                    )?;
                    for inv in &report.invalid_list_files {
                        writeln!(out, "  - Playlist/{}: {}", inv.file_name, inv.reason)?;
                    }
                }
            }
            Ok(())
        }
        Command::Show { target, json } => {
            let detail = show_playlist(&mount, &target)?;
            if json {
                write_json_pretty(out, &detail)?;
            } else {
                let kind = if detail.is_system { "system" } else { "user" };
                let order = if detail.orphan {
                    "orphan (not in PlayListN_Sort)"
                } else {
                    "in PlayListN_Sort"
                };
                let crc = if detail.crc_valid { "valid" } else { "INVALID" };
                let h_ok = if detail.header_crc_valid { "ok" } else { "BAD" };
                let p_ok = if detail.payload_crc_valid {
                    "ok"
                } else {
                    "BAD"
                };
                writeln!(
                    out,
                    "Playlist: {} (ID {} / 0x{:06x})",
                    detail.name, detail.id, detail.id
                )?;
                writeln!(out, "Kind:     {kind}")?;
                writeln!(out, "Order:    {order}")?;
                writeln!(out, "Tracks:   {}", detail.track_count)?;
                writeln!(out, "CRC-32:   {crc} (header: {h_ok}, payload: {p_ok})")?;
                for entry in &detail.tracks {
                    match &entry.track {
                        Some(t) => {
                            let artist = if t.artist.is_empty() {
                                "<unknown artist>"
                            } else {
                                &t.artist
                            };
                            let title = if t.title.is_empty() {
                                &t.filename
                            } else {
                                &t.title
                            };
                            writeln!(
                                out,
                                "{:>3}. [{}] {artist} - {title} | {} | {}",
                                entry.index, entry.track_id, t.album, t.path
                            )?;
                        }
                        None => {
                            writeln!(
                                out,
                                "{:>3}. [{}] <unresolved track ID>",
                                entry.index, entry.track_id
                            )?;
                        }
                    }
                }
            }
            Ok(())
        }
        Command::Set(args) => {
            let placement = if args.top {
                SortPlacement::Top
            } else if args.bottom {
                SortPlacement::Bottom
            } else {
                SortPlacement::KeepOrTop
            };

            let mut announce_backup = |backup: &Path| -> Result<()> {
                writeln!(out, "Backup saved to: {}", backup.display())?;
                out.flush()?;
                Ok(())
            };
            let mut opts = SetOptions {
                placement,
                dry_run: args.dry_run,
                no_backup: args.no_backup,
                force: args.force,
                backup_root,
                on_backup: Some(&mut announce_backup),
            };

            let outcome = match (&args.ids, &args.from_m3u) {
                (Some(ids), None) => set_playlist(&mount, &args.name, ids, &mut opts)?,
                (None, Some(m3u_path)) => {
                    set_playlist_from_m3u(&mount, &args.name, m3u_path, &mut opts)?
                }
                _ => unreachable!("clap ArgGroup enforces exactly one of --ids or --from-m3u"),
            };

            let verb = if outcome.dry_run {
                if outcome.created {
                    "[dry-run] Would create"
                } else {
                    "[dry-run] Would update"
                }
            } else if outcome.created {
                "Created"
            } else {
                "Updated"
            };
            writeln!(
                out,
                "{verb} playlist {:?} (ID {}, {} track(s), gen_flag=0x{:02x}, sort position #{})",
                outcome.name,
                outcome.playlist_id,
                outcome.track_count,
                outcome.gen_flag,
                outcome.sort_index + 1,
            )?;
            Ok(())
        }
        Command::Sync(args) => {
            let mut announce_backup = |backup: &Path| -> Result<()> {
                writeln!(out, "Backup saved to: {}", backup.display())?;
                out.flush()?;
                Ok(())
            };
            let mut opts = SyncOptions {
                prune: args.prune,
                dry_run: args.dry_run,
                no_backup: args.no_backup,
                force: args.force,
                backup_root,
                on_backup: Some(&mut announce_backup),
            };

            let outcome = sync_playlists(&mount, &args.m3u_dir, &mut opts)?;

            let has_changes = !outcome.created.is_empty()
                || !outcome.updated.is_empty()
                || !outcome.pruned.is_empty()
                || outcome.sort_updated;

            if !has_changes {
                let prefix = if outcome.dry_run { "[dry-run] " } else { "" };
                writeln!(
                    out,
                    "{prefix}Already in sync ({} playlist(s) unchanged).",
                    outcome.unchanged.len()
                )?;
                return Ok(());
            }

            let create_verb = if outcome.dry_run {
                "[dry-run] Would create"
            } else {
                "Created"
            };
            let update_verb = if outcome.dry_run {
                "[dry-run] Would update"
            } else {
                "Updated"
            };
            let prune_verb = if outcome.dry_run {
                "[dry-run] Would prune"
            } else {
                "Pruned"
            };

            for item in &outcome.created {
                writeln!(
                    out,
                    "{create_verb} playlist {:?} (ID {}, {} track(s))",
                    item.name, item.id, item.track_count
                )?;
            }
            for item in &outcome.updated {
                writeln!(
                    out,
                    "{update_verb} playlist {:?} (ID {}, {} track(s))",
                    item.name, item.id, item.track_count
                )?;
            }
            for item in &outcome.unchanged {
                writeln!(
                    out,
                    "Unchanged playlist {:?} (ID {}, {} track(s))",
                    item.name, item.id, item.track_count
                )?;
            }
            for item in &outcome.pruned {
                writeln!(
                    out,
                    "{prune_verb} playlist {:?} (ID {})",
                    item.name, item.id
                )?;
            }

            let summary_prefix = if outcome.dry_run {
                "[dry-run] Sync plan"
            } else {
                "Sync complete"
            };
            let sort_note = if outcome.sort_updated
                && outcome.created.is_empty()
                && outcome.updated.is_empty()
                && outcome.pruned.is_empty()
            {
                ", PlayListN_Sort updated"
            } else {
                ""
            };
            writeln!(
                out,
                "{summary_prefix}: {} created, {} updated, {} unchanged, {} pruned{sort_note} (gen_flag=0x{:02x}).",
                outcome.created.len(),
                outcome.updated.len(),
                outcome.unchanged.len(),
                outcome.pruned.len(),
                outcome.gen_flag,
            )?;
            Ok(())
        }
        Command::Delete {
            target,
            dry_run,
            no_backup,
            force,
        } => {
            let mut announce_backup = |backup: &Path| -> Result<()> {
                writeln!(out, "Backup saved to: {}", backup.display())?;
                out.flush()?;
                Ok(())
            };
            let mut opts = DeleteOptions {
                dry_run,
                no_backup,
                force,
                backup_root,
                on_backup: Some(&mut announce_backup),
            };

            let outcome = delete_playlist(&mount, &target, &mut opts)?;

            let verb = if outcome.dry_run {
                "[dry-run] Would delete"
            } else {
                "Deleted"
            };
            let sort_note = if outcome.removed_from_sort {
                "removed from PlayListN_Sort"
            } else {
                "not present in PlayListN_Sort"
            };
            writeln!(
                out,
                "{verb} playlist {:?} (ID {}, {sort_note})",
                outcome.name, outcome.playlist_id
            )?;
            Ok(())
        }
    }
}

fn write_json_pretty(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| Error::InvalidInput(format!("JSON serialization failed: {err}")))?;
    writeln!(out, "{text}")?;
    Ok(())
}
