# Commands

[Back to README](../README.md)

| Command | What it does |
| --- | --- |
| `plan` | Compare `pool.toml` with the live disks and merged view. |
| `apply` | Mount disks, update mergerfs, and set standby timers. Needs root. `--dry-run` prints the plan; `--prepare SERIAL` confirms formatting a new disk. |
| `mount` | Mount the built-in FUSE pool. `--install-systemd [--config PATH]` writes and enables the systemd unit; `--remove-systemd` disables and removes it. |
| `doctor` | Print a read-only checklist of configured disks, mergerfs, the pool mount, and config errors. |
| `selftest [--yes] [standby [DRIVE] \| smart [DRIVE] \| fuse \| views \| sampler \| sleep-hold]` | Exercise disk standby, SMART, the built-in pool, views, sampling, and sleep hold with one status line per check. Needs root for hardware, loop, and FUSE checks; other checks print `skip` and the command exits zero. `--yes` confirms standby transitions. |
| `watch` | Follow reads on the merged view and run playback tasks. `--play PATH` plays a file through the binge cache; `--player PROGRAM` sets the player (default `mpv`). |
| `lose DRIVE` | Report what a disk failure would lose and write a dated re-download list. |
| `intake event` / `intake confirm SERIAL` | Handle a new disk from udev and approve it. |
| `scrub` | Check file hashes over the configured cycle with low I/O priority. `--once` runs one pass; `--status` prints the current state. |
| `find TEXT` | Search titles, filenames, and release groups in the catalog. |
| `audit` | Report anime library findings by show from the catalog. All checks run by default. Use any combination of `--missing`, `--duplicates`, `--broken`, `--upgrades`, and `--storage` to select checks. |
| `health` | Check SMART trends and send alerts to the configured ntfy topic. |
| `wrapped` | Summarize a UTC year of reads, opens, binges, and unused shows. |
| `views` | Build the symlink view tree (`--mount` serves it over FUSE). |
| `tui` | Open the dashboard. |

Also available: `scan`, `verify`, `dupes`, `gaps`, `set-count`, `crc check`, `shelf list`, `wake SHOW`, `shelve DRIVE`, `fans`, `temp`, `temp --hottest`.

## Library audit

`hddctl audit --json` includes disk notices and per-show findings. Each episode lists its paths once, with any duplicate, upgrade, or file problems attached. `--fixable` limits findings to deletion or rename candidates. Audit opens the catalog read-only and never opens a library file. Disks that Linux reports as suspended show `skipped, disk asleep`. Their cached names and sizes still count toward inventory and placement.

`--missing` checks between the first and last observed whole episode in each season and lists OVA, SP, NC, season-zero and episode-zero specials separately. `--duplicates` uses the existing resolution, release version, and size ranking for its preferred copy, excluding empty, incomplete, and known mismatched copies. `--upgrades` lists usable 720p and 1080p alternatives and distinct named release groups without ranking them. `--broken` uses the scan's cached file sizes and MKV/MP4 header signatures and flags incomplete names such as `.part`, `.tmp`, and `[incomplete]`. `--storage` reports logical bytes per disk and flags shows spanning disks.
