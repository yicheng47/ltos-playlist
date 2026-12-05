# ltos-playlist

`ltos-playlist` compiles standard `.m3u`/`.m3u8` playlists into native Lotoo LTOS DAP playlist files (`Playlist/LISTN_*` and `Playlist/PlayListN_Sort`) by resolving track paths directly against the player's `MEDIA_SYSTEM/MemDB` index, so you can build and sync playlists from your computer without duplicating a single audio file on the SD card.

> [!NOTE]
> `ltos-playlist` is an independent, unofficial open-source tool and is not affiliated with or endorsed by Lotoo / Infomedia. Every write command (`set`, `sync`, `delete`) runs a fail-closed preflight verification first and saves a full timestamped backup of `<mount>/Playlist/` locally (`~/Library/Caches/ltos-playlist/backups/` on macOS, `$XDG_CACHE_HOME/ltos-playlist/backups/` or `~/.cache/ltos-playlist/backups/` on Linux) before touching the device unless `--no-backup` is passed.

## Compatibility

| Player | Firmware | Status | Notes |
| --- | --- | --- | --- |
| Lotoo PAW GT2 | LTOS 1.6.x | Verified | Read/write tested end-to-end on hardware |
| Other LTOS players (e.g. PAW 6000, PAW Gold Touch / LPGT) | LTOS | Untested | Run `ltos-playlist check` and `--dry-run` before any write |

Before writing to an untested player or firmware version, run `ltos-playlist check` to verify that `PlayListN_Sort`, every `Playlist/LISTN_*` checksum, and all existing user playlist track references match what `ltos-playlist` expects. Writes refuse to proceed if preflight detects any mismatch (pass `--force` only when explicitly recovering a pre-existing broken playlist).

## Install

Requires Rust 1.95 or later:

```sh
git clone https://github.com/yicheng47/ltos-playlist.git
cd ltos-playlist
cargo install --path .
```

## Mount Detection

Every subcommand accepts `--mount <PATH>` or the `LTOS_MOUNT` environment variable pointing at the mounted SD card root (the directory containing `MEDIA_SYSTEM/` and `Playlist/`). On macOS, when `--mount` and `LTOS_MOUNT` are omitted, `ltos-playlist` automatically scans `/Volumes/*` for a single mounted volume containing both `MEDIA_SYSTEM/MemDB` and `Playlist/PlayListN_Sort`; on other platforms, or when zero or multiple LTOS volumes are mounted, pass `--mount` or set `LTOS_MOUNT`.

## Usage

### Verify a mounted player (read-only)

```sh
ltos-playlist check
ltos-playlist check --json
```

### Browse and search indexed tracks

```sh
ltos-playlist tracks
ltos-playlist tracks --search "quartet"
ltos-playlist tracks --search "jazz" --json
```

### List and inspect native playlists

```sh
ltos-playlist list
ltos-playlist list --json

ltos-playlist show "Evening Mix"
ltos-playlist show id:1048834
ltos-playlist show "name:Evening Mix" --json
```

### Create or update a single playlist

```sh
# From an .m3u / .m3u8 file (preview first with --dry-run)
ltos-playlist set "Evening Mix" --from-m3u ./playlists/Evening\ Mix.m3u8 --dry-run
ltos-playlist set "Evening Mix" --from-m3u ./playlists/Evening\ Mix.m3u8

# Directly from MemDB track IDs, with optional PlayListN_Sort placement
ltos-playlist set "Focus" --ids 1001,1002,1003 --top
ltos-playlist set "Archive" --ids 1004,1005 --bottom
```

### Sync a directory of `.m3u` / `.m3u8` files

`sync` scans `<M3U_DIR>` non-recursively (filename stem becomes the playlist name), validates and resolves every file against `MemDB` up front, and writes all changes plus `PlayListN_Sort` transactionally under a single lock and one backup. By default `sync` is non-destructive and leaves other existing user playlists untouched; pass `--prune` to delete absent user playlists. Updated playlists keep their existing order in `PlayListN_Sort`, while newly created playlists are placed deterministically at the top in sorted order. System playlists (`ID <= 0x100101`) are never modified or deleted, even with `--prune` or `--force`.

```sh
# Preview sync plan
ltos-playlist sync ./playlists --dry-run

# Create/update synced playlists without deleting other user playlists
ltos-playlist sync ./playlists

# Mirror directory (also delete absent user playlists; system playlists stay protected)
ltos-playlist sync ./playlists --prune
```

### Delete a user playlist

```sh
ltos-playlist delete "Evening Mix" --dry-run
ltos-playlist delete "Evening Mix"
ltos-playlist delete id:1048834
```

## Safety Guarantees

- **Fail-closed preflight:** Every write (`set`, `sync`, `delete`) verifies `PlayListN_Sort`, 100% of `Playlist/LISTN_*` CRCs, and all existing user playlist track references in `MemDB` before mutating anything.
- **Automatic local backup:** Before writing, `<mount>/Playlist/` is copied to the local cache directory and the backup path is printed and flushed before device mutation.
- **Transactional staging and rollback:** Files are staged and `fsync`ed before atomic rename, with `PlayListN_Sort` committed last. If a rename fails mid-transaction, prior changes are rolled back automatically; if rollback itself fails, original bytes remain preserved in `.ltos-recovery-*` files.
- **System playlist protection:** IDs `<= 0x100101` (such as Favorites and `PLAYING`) are strictly protected from modification or deletion.
- **Mount-scoped locking:** Concurrent writers serialize via an OS lock on the mounted `Playlist/` directory so parallel invocations cannot collide on playlist IDs or drop `PlayListN_Sort` updates.

## LTOS Format Summary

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

## License

MIT — see [LICENSE](LICENSE).
