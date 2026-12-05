# ltos-playlist

**Sync standard `.m3u` / `.m3u8` playlists directly onto Lotoo LTOS digital audio players — no duplicate audio files.**

`ltos-playlist` compiles plain-text `.m3u`/`.m3u8` playlists into native Lotoo LTOS binary playlists (`Playlist/LISTN_*` and `Playlist/PlayListN_Sort`) by resolving track paths against the player's `MEDIA_SYSTEM/MemDB` index. Manage playlists on your computer (or let an AI agent curate them), plug in your player, and sync in one command.

> [!NOTE]
> Independent, unofficial open-source project (MIT) — not affiliated with or endorsed by Lotoo / Infomedia. Every write command runs a fail-closed preflight check first and automatically saves a timestamped local backup of `<mount>/Playlist/` before touching the device.

```text
$ ltos-playlist sync ./playlists
Backup saved to: ~/Library/Caches/ltos-playlist/backups/20261205-090308-209-p26379
Created playlist "HK Noir" (ID 1048859, 37 track(s))
Created playlist "Hip-Hop Radio" (ID 1048860, 36 track(s))
Created playlist "Midnight Modal" (ID 1048861, 28 track(s))
Created playlist "Rock Radio" (ID 1048862, 37 track(s))
Created playlist "Velvet Groove" (ID 1048863, 36 track(s))
Unchanged playlist "J-Pop Radio" (ID 1048858, 37 track(s))
Sync complete: 5 created, 0 updated, 1 unchanged, 0 pruned (gen_flag=0x51).

$ ltos-playlist list
PlayListN_Sort: ok (8 entries)
POS  ID       KIND   TRACKS  CRC     NAME
1    1048859  user       37  ok      HK Noir
2    1048860  user       36  ok      Hip-Hop Radio
3    1048861  user       28  ok      Midnight Modal
4    1048862  user       37  ok      Rock Radio
5    1048863  user       36  ok      Velvet Groove
6    1048858  user       37  ok      J-Pop Radio
7    1048578  system    100  ok      LISTN_1048578
8    1048577  system    108  ok      LISTN_1048577
```

## Quick Start

Requires Rust 1.95+ (macOS auto-detects a single mounted LTOS volume under `/Volumes/*`; on Linux/Windows or with multiple volumes, pass `--mount <PATH>` or set `LTOS_MOUNT`).

### 1. Install

```sh
cargo install --git https://github.com/yicheng47/ltos-playlist.git
```

Or install from a local clone:

```sh
git clone https://github.com/yicheng47/ltos-playlist.git
cd ltos-playlist
cargo install --path .
```

### 2. Verify your mounted player (read-only)

Plug in your Lotoo player in USB storage mode and run `check` before writing anything:

```sh
ltos-playlist check
```

### 3. Write a `.m3u8` playlist

Use `ltos-playlist tracks` to see the exact paths indexed in `MemDB`, then create one `.m3u8` file per playlist (the filename stem becomes the playlist name on the player):

```m3u8
#EXTM3U
# playlists/Evening Mix.m3u8
music/Jazz/Miles Davis/Kind Of Blue/01. So What.flac
music/Jazz/Bill Evans/Waltz For Debby/01. My Foolish Heart.flac
music/Ambient/Brian Eno/Ambient 1/01. 11.flac
```

### 4. Preview and sync

```sh
# Always preview first
ltos-playlist sync ./playlists --dry-run

# Sync to the player (creates/updates playlists; leaves other user playlists untouched)
ltos-playlist sync ./playlists

# Verify checksums and track references after writing, then safely eject
ltos-playlist check
```

## Quick Start for AI Coding Agents

`ltos-playlist` exposes structured `--json` output on read commands and deterministic `--dry-run` previews on write commands, making it straightforward for Claude Code, Codex, Antigravity, or any local agent to curate and sync playlists from your DAP's exact library.

### Agent workflow

```sh
# 1. Confirm mount health and current playlists
ltos-playlist check --json
ltos-playlist list --json

# 2. Export the exact indexed catalog (use exact `path` strings verbatim)
ltos-playlist tracks --json

# 3. Write curated UTF-8 .m3u8 files using exact MemDB paths, then dry-run
ltos-playlist sync ./playlists --dry-run

# 4. Sync and verify (never pass --prune or --force without user approval)
ltos-playlist sync ./playlists
ltos-playlist check --json
```

> [!TIP]
> Always pull track paths verbatim from `ltos-playlist tracks --json` rather than guessing filenames. Libraries copied over macOS SMB/exFAT can contain Unicode Private Use Area characters (e.g. `\uf022` for `:`, `\uf029` for trailing `.`) inside `MemDB`, and exact strings guarantee 100% resolution.

### Example prompt to paste into your agent

```text
My Lotoo DAP is mounted. Use `ltos-playlist check --json` and `ltos-playlist tracks --json`
to inspect my library, curate a 30-track late-night jazz & ambient `.m3u8` playlist into
`./playlists/Midnight Modal.m3u8` (no duplicate tracks, no consecutive same-artist tracks,
exact MemDB paths), preview with `ltos-playlist sync ./playlists --dry-run`, and ask me
before running the live sync.
```

## Compatibility

| Player | Firmware | Status | Notes |
| --- | --- | --- | --- |
| Lotoo PAW GT2 | LTOS 1.6.x | **Verified** | Read/write tested end-to-end on hardware |
| Other LTOS players (PAW 6000, PAW Gold Touch / LPGT, etc.) | LTOS | Untested | Run `ltos-playlist check` and `--dry-run` before any write |

Writes refuse to proceed if preflight detects any mismatch in `PlayListN_Sort`, `LISTN_*` CRCs, or existing user track references (pass `--force` only when explicitly recovering a pre-existing broken playlist). If you test on another LTOS model, please open an issue with your `ltos-playlist check` output so we can update this table.

## Command Reference

Every subcommand accepts `--mount <PATH>` or `LTOS_MOUNT=<PATH>` pointing at the SD card root (the directory containing `MEDIA_SYSTEM/` and `Playlist/`).

```sh
# Read-only inspection
ltos-playlist check [--json]
ltos-playlist tracks [--search "quartet"] [--json]
ltos-playlist list [--json]
ltos-playlist show "Evening Mix"          # or id:1048834 / "name:Evening Mix" [--json]

# Create or update a single playlist
ltos-playlist set "Evening Mix" --from-m3u "./playlists/Evening Mix.m3u8" --dry-run
ltos-playlist set "Evening Mix" --from-m3u "./playlists/Evening Mix.m3u8"
ltos-playlist set "Focus" --ids 1001,1002,1003 --top      # or --bottom

# Sync a whole directory of .m3u / .m3u8 files (non-recursive)
ltos-playlist sync ./playlists --dry-run
ltos-playlist sync ./playlists            # non-destructive; keeps other user playlists
ltos-playlist sync ./playlists --prune    # mirrors directory; deletes absent user playlists

# Delete a user playlist (system playlists are always protected)
ltos-playlist delete "Evening Mix" --dry-run
ltos-playlist delete "Evening Mix"        # or id:1048834
```

`sync` validates and resolves every `.m3u`/`.m3u8` file up front and commits all playlist files plus `PlayListN_Sort` transactionally under one lock and one backup. Updated playlists keep their position in `PlayListN_Sort`; newly created playlists are placed deterministically at the top in sorted order. System playlists (`ID <= 0x100101`, such as Favorites and `PLAYING`) are never modified or deleted, even with `--prune` or `--force`.

## Safety Guarantees

- **Fail-closed preflight:** Every write (`set`, `sync`, `delete`) verifies `PlayListN_Sort`, 100% of `Playlist/LISTN_*` CRCs, and all existing user playlist track references in `MemDB` before mutating anything.
- **Automatic local backup:** Copies `<mount>/Playlist/` to `~/Library/Caches/ltos-playlist/backups/` (macOS) or `$XDG_CACHE_HOME/ltos-playlist/backups/` / `~/.cache/ltos-playlist/backups/` (Linux) and prints the backup path before touching the device (skip with `--no-backup`).
- **Transactional staging & rollback:** Stages and `fsync`s files before atomic rename with `PlayListN_Sort` committed last; rolls back automatically on failure and preserves original bytes in `.ltos-recovery-*` if rollback itself fails.
- **System playlist protection:** IDs `<= 0x100101` (Favorites, `PLAYING`, etc.) cannot be overwritten or deleted.
- **Mount-scoped lock & macOS hygiene:** Serializes concurrent writers via an OS lock on `Playlist/` and cleans macOS AppleDouble (`._*`) sidecars automatically on write.

## Technical Format Spec

<details>
<summary>LTOS binary format specification (<code>HEAT</code> playlists &amp; <code>MEDIA_SYSTEM/MemDB</code>)</summary>

### `HEAT` playlist containers (`Playlist/LISTN_*`, `Playlist/PlayListN_Sort`)

LTOS stores both individual playlists (`LISTN_<id>`) and the master sort index (`PlayListN_Sort`) in a binary `HEAT` container with a fixed 544-byte (`0x220`) header followed by `count` 8-byte little-endian records:

- `0x000..0x004`: ASCII magic `"HEAT"`
- `0x004..0x008`: constant `0x00000218` (u32 LE)
- `0x008..0x00c`: playlist ID (u32 LE; `19` for `PlayListN_Sort`, `<= 0x100101` for system lists, `>= 0x100102` for user lists)
- `0x00c..0x010`: record type (u32 LE; `19` for `LISTN_*`, `33` for `Newlylist/NEWLYL_*`, `144` for `PlayListN_Sort`)
- `0x010..0x210`: NUL-terminated UTF-16LE display name (512 bytes; up to 255 UTF-16 code units; `"ALL_PLAYLIST"` for `PlayListN_Sort`)
- `0x210..0x214`: header entry count (u32 LE)
- `0x214..0x218`: header CRC-32 over `0x000..0x214` (**u32 BE**)
- `0x218..0x21c`: payload CRC-32 over `0x21c..EOF` (**u32 BE**)
- `0x21c..0x220`: payload entry count (u32 LE; matches `0x210`)
- `0x220..EOF`: 8-byte entries `(id: u32 LE, entry_type: u16 LE, flag: u16 LE)`, where track entries use `entry_type = 24` with the library generation flag (`MEDIA_SYSTEM/System_Data[0x4e]`) and sort entries use `entry_type = 19, flag = 0`

Both checksums use non-reflected IEEE CRC-32 (`poly = 0x04C11DB7`, `init = 0x00000000`, `refin = false`, `refout = false`, `xorout = 0x00000000`).

### `MEDIA_SYSTEM/MemDB`

`MemDB` is organized into 16 KB (`0x4000`) slotted pages. Page 0 holds index descriptors pointing to `(page, slot, len)` records in data pages at file offset `(page + 1) * 0x4000` (with 16-bit slot directory offsets stored at `slot / 2` and flag bit `0x8000`). Entity descriptors (`kind` 1 = folder, 4 = song, 5 = artist, 6 = album, 7 = genre, 10 = album artist) and 20-byte master track descriptors map each numeric track ID to its metadata and reconstructed SD-card relative path (stripping the root `/dev/rd*` folder). Strings are UTF-16LE by default, or 8-bit when flag bit `0x20` is set.

</details>

## License

MIT — see [LICENSE](LICENSE).
