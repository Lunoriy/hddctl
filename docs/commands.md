# Commands

[Back to README](../README.md)

Every command takes `--config FILE` (default `pool.toml`).

| Command | What it does |
| --- | --- |
| `plan` | Compare `pool.toml` with the live disks and merged view. |
| `apply` | Mount disks, update mergerfs, and set standby timers. Needs root. `--dry-run` prints the plan; `--prepare SERIAL` confirms formatting a new disk. |
| `mount` | Mount the built-in FUSE pool. `--install-systemd [--config PATH]` writes and enables the systemd unit plus the nightly rescan timer when `[fuse] rescan_hour` is set; `--remove-systemd` disables and removes them. |
| `catalog rescan [--full]` | Scan mounted branches into the catalog and print new, changed, and deleted files per disk. The default skips sleeping disks and keeps their catalog entries; `--full` wakes them first. |
| `scan DRIVE` | Update the catalog from one configured drive's mount. |
| `doctor` | Print a read-only checklist of configured disks, encryption, mergerfs, the pool mount, config errors, and data-disk catalog snapshots. Use sudo to inspect a root-only key file. |
| `recover --from PATH` | Restore `pool.toml` and the catalog from a disk snapshot. Dry-run by default; `--yes` writes missing files, and `--force` overwrites existing ones. |
| `encryption setup\|on\|off\|unlock\|lock` | Manage LUKS2 on the configured pool disks. Requires root and defaults to a dry run. |
| `selftest [--yes] [standby [DRIVE] \| smart [DRIVE] \| fuse [--size-bytes N] \| views \| sampler \| sleep-hold]` | Exercise disk standby, SMART, the built-in pool, views, sampling, and sleep hold with one status line per check. Needs root for hardware, loop, and FUSE checks; other checks print `skip` and the command exits zero. `--yes` confirms standby transitions. |
| `watch` | Follow reads on the merged view and run playback tasks. `--play PATH` plays a file through the binge cache; `--player PROGRAM` sets the player (default `mpv`). |
| `lose DRIVE [--json]` | Report what a disk failure would lose and write a dated re-download list. |
| `intake event [DEVICE]` / `intake confirm SERIAL` | Handle a new disk from udev and approve it. |
| `scrub` | Check file hashes over the configured cycle with low I/O priority. `--once` runs one pass; `--status` prints the current state. |
| `verify [PATH] [--disk DRIVE] [--all]` | Verify cataloged files against their BLAKE3 hashes. Sends an ntfy alert when changed bytes are found. |
| `find TEXT` | Search titles, filenames, and release groups in the catalog. |
| `dupes [--json]` | Find alternate releases of the same episode. |
| `gaps [--json]` | List missing episodes by show and season. |
| `set-count SHOW COUNT [--season N]` | Set a manual expected episode count for a show and season. |
| `audit [--missing] [--duplicates] [--broken] [--upgrades] [--storage] [--fixable] [--json]` | Report anime library findings by show from the catalog. All checks run by default. |
| `anilist sync [--apply]` | Look up cataloged shows on AniList and fill expected episode counts. Dry-run by default. |
| `crc check [PATH] [--all] [--json]` | Check CRC32 tags in release filenames. |
| `shelf list` | List shelved drives and their cataloged sizes. |
| `wake SHOW` | Mount one disk that holds the specified show. |
| `shelve DRIVE` | Remove a disk from the merged view and unmount it by request. |
| `migrate [--dry-run] [--branches PATH,PATH] [--json]` | Print a dry-run plan to move a mergerfs pool to the built-in pool. `--branches` overrides the branch list read from `/proc/mounts`. |
| `migrate --apply --yes` | Move shows one at a time through branch paths. `--resume` continues from the journal; `--rollback` restores recorded moves. |
| `health` | Check SMART trends and send alerts to the configured ntfy topic. |
| `fans [--output PATH]` | Write a fan2go sensor and curve stub, by default to `contrib/fan2go/fan2go.yaml`. |
| `temp [--hottest]` | Print live or cached drive temperatures. |
| `wrapped [--year YYYY] [--json]` | Summarize a UTC year of reads, opens, binges, and unused shows. |
| `views [--mount]` | Build the symlink view tree (`--mount` serves it over FUSE). |
| `tui` | Open the dashboard. |

## AniList expected counts

`hddctl anilist sync` queries the AniList GraphQL API by show title and fills `expected_counts` per show and season. `hddctl gaps` and `hddctl audit --missing` use these counts to report missing episodes through the expected count.

It is a dry run by default and prints what it would set; `--apply` writes the catalog. A count set with `hddctl set-count` is marked manual and always wins. Later syncs refresh rows that came from AniList. OVA, special, and unknown or zero episode counts are skipped and reported.

Responses are cached in `<catalog>.anilist-cache.json` so repeat runs do not query the API again. Requests are rate limited to stay under the AniList limit, with a short timeout and a few retries. Set `HDDCTL_ANILIST_URL` to use a different GraphQL endpoint and `HDDCTL_ANILIST_CACHE` to change the cache path.

## Catalog backup and recovery

Each data disk carries a backup at `<mount>/.hddctl/catalog.snapshot` and `<mount>/.hddctl/pool.toml`. The snapshot is a SQLite copy of the catalog with a format version, plus the `pool.toml` bytes needed to rebuild the local config. `hddctl recover --from <mount-or-.hddctl>` reads one disk's backup and shows what it would restore. It accepts a mounted disk root or the `.hddctl` directory.

`recover` is a dry run by default. Add `sudo` when the target config or catalog is root-owned, and `--yes` to write. Existing config or catalog files are refused unless you also pass `--force`. A missing or corrupted snapshot is refused with an error.

`hddctl doctor` reports missing, old, or unreadable snapshots on mounted awake data disks. Sleeping, locked, and unmounted disks are skipped.

## Crash safety

After `kill -9` or power loss, a file being written through the pool can be partial at its target path; bytes already written stay readable, and hddctl cannot roll back streaming file data. A crash can also leave an orphan file or directory on the branch that the catalog does not know about.

On mount, hddctl clears a stale pool mount from a dead daemon, ignores a stale lock file (the advisory lock is released when the process dies), and rescans awake branches. The rescan reconciles catalog rows with the branch, adds orphans, removes rows for missing files, and refreshes the disk snapshot. `hddctl catalog rescan` does the same on demand; the nightly rescan timer runs it for mounted disks. Uncommitted SQLite catalog transactions roll back through the rollback journal, so the catalog opens with `PRAGMA integrity_check` returning `ok`.

Catalog snapshots and `pool.toml` backups are written to temporary files and renamed into place, so a crash keeps the previous complete backup. `hddctl doctor` reports a snapshot that is missing, old, or unreadable.

## Pool encryption

Install the `cryptsetup` package. Run each command with `sudo` and add `--yes` to apply it.

- `encryption setup` puts a LUKS2 header on each configured data disk and generates the key file if needed. It verifies existing LUKS2 disks with the current key before formatting any new disks. The write checks signature-free disks for raw data, which can take time on a large disk.
- `encryption on` checks the key and connected LUKS2 disks, then sets `encryption.enabled = true`. Run `apply` to unlock and mount them. For a newly formatted mapper, set `prepare = true` on that drive and use `apply --prepare SERIAL` once to create ext4.
- `encryption off` closes mappings and sets `encryption.enabled = false`. The data stays encrypted.
- `encryption unlock` and `encryption lock` open or close the mappings immediately. Unmount the FUSE pool and its disk mounts before locking or turning encryption off.

Move existing data off a disk before setup. To erase a disk, use `setup --yes --force --wipe --confirm-serial SERIAL` and type each affected serial exactly. This erases existing signatures for reformatting. System disks and in-use disks are refused.

## Catalog-first FUSE pool

The built-in FUSE pool answers `readdir`, `lookup`, `getattr`, `readlink`, and `access` from the SQLite catalog. Browsing the pool root, show folders, or files does not stat, open, or read branch paths, so sleeping disks stay asleep. Set `[fuse] wake_on_open = true` to make `open()` the only operation that wakes a file's disk; data still comes from the branch path after the wake. A failed wake returns `EIO` after `wake_timeout_seconds`.

Pool writes (`create`, `mkdir`, `write`, `setattr` size, `rename`, `link`, `unlink`, and `rmdir`) update the catalog in the same SQLite transaction as the file operation. A failed operation rolls the catalog back, and a readdir immediately after a write shows the change without a rescan. When a written file is flushed or released, the pool reads its container header and stores it in the catalog row; a header read failure keeps the file and stores `no header` with the reason.

With `[fuse] passthrough = "auto"` (the default), reads and writes of an opened file go straight to the backing file on its branch disk instead of through the userspace pool loop. Passthrough needs kernel 6.9 or newer and the `FUSE_PASSTHROUGH` capability. If either is missing, the mount logs one line and falls back to userspace I/O. A file whose backing registration fails also stays on userspace I/O. Opened files are still checked for read-only mounts. On write close, the pool refreshes the catalog entry, container header, and disk snapshot from the backing file. Use `passthrough = "off"` to disable it.

Use `hddctl catalog rescan` for changes made outside the pool, such as copies onto a mounted branch. It reports new, changed, and deleted files for each disk. Add `--full` to wake sleeping disks and rescan them; the default leaves sleeping disks and their catalog entries untouched.

If a branch returns an I/O error or disappears, the pool returns a clear error (`EIO` or the filesystem errno) to that caller and does not hang. It rolls back the catalog transaction for the failed operation, so a failed write never leaves a catalog row with bytes that are not on disk. The branch is marked failed/offline in `<catalog>.branch-health`; other branches keep serving reads and writes, and `hddctl doctor` shows a `branch <name>: failed (offline, ...)` line with level `fail`. Once a branch responds to a small write probe again, the pool clears the mark and resumes using it; remounting a disappeared branch or restarting the pool also clears stale marks. `ENOSPC` is reported to the caller but does not mark a branch as failed.

## Library audit

`hddctl audit --json` includes disk notices and per-show findings. Each episode lists its paths once, with any duplicate, upgrade, or file problems attached. `--fixable` limits findings to deletion or rename candidates. Audit opens the catalog read-only and never opens a library file or wakes a disk for header checks. Disks that Linux reports as suspended show `skipped, disk asleep`. Their cached names, sizes, and container headers still count toward inventory and findings.

`--missing` checks between the first and last observed whole episode in each season and lists OVA, SP, NC, season-zero and episode-zero specials separately. `--duplicates` uses the existing resolution, release version, and size ranking for its preferred copy, excluding empty, incomplete, and known mismatched copies. `--upgrades` lists usable 720p and 1080p alternatives and distinct named release groups without ranking them. `--broken` uses the scan's cached file sizes and stored container headers. It flags incomplete names such as `.part`, `.tmp`, and `[incomplete]`, files with a missing or unreadable header, zero-byte files, container mismatches, and headers with zero duration or under 10 seconds. `--storage` reports logical bytes per disk and flags shows spanning disks.

## Migration plan

`hddctl migrate --dry-run` changes nothing. It reads mergerfs branches and options (`category.create`, `minfreespace`) from `/proc/mounts`, or takes branches from `--branches`. It checks each branch's filesystem, size, free space, mount state, and config entry. It refuses when a branch is not in `pool.toml`, has zero free space, or holds a file path that another branch also holds.

Under `allocation = "show"`, the plan groups each `category/show` as clean (one disk and its home), split across disks, or pinned to a different disk. Shows are assigned largest first to the awake disk with the most usable free space (free space minus `minfreespace`). Moves are sorted by bytes, and the plan refuses a move that would overfill a disk. Sleeping disks are skipped without probing; their file placement comes from the catalog index. The plan lists ordered steps with a rollback note for each step: unmount mergerfs, write `pool.toml`, move shows, start the built-in pool, verify, and remove the old mount unit.

`hddctl migrate --apply --yes` moves each show in the plan one at a time. It writes `/var/lib/hddctl/migrate-journal.json` before each step. Each step records the show, source path, target path, bytes, disk, and state. The journal path can be overridden with `HDDCTL_MIGRATE_JOURNAL`. Files move through the branch paths, not through the mergerfs mount, and the mergerfs mount is not changed. A file is copied, its size and a checksum of its first and last megabyte are verified, and only then is the source removed. A failed check stops the run, keeps the source, and exits 1. A move is refused when the target would drop below `minfreespace`. Only the source and target disks of a move are woken; other sleeping disks are not touched. Progress prints bytes done and bytes left per show, then a summary of moved, skipped, and failed shows.

`hddctl migrate --resume` reads the journal and continues pending steps after a crash or power loss. `hddctl migrate --rollback` reads the journal only and copies verified files back to their source paths. If a file changed after the move, rollback refuses that show and names the file.
