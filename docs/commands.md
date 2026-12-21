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
| `health` | Check SMART trends and send alerts to the configured ntfy topic. |
| `wrapped` | Summarize a UTC year of reads, opens, binges, and unused shows. |
| `views` | Build the symlink view tree (`--mount` serves it over FUSE). |
| `tui` | Open the dashboard. |

Also available: `scan`, `verify`, `dupes`, `gaps`, `set-count`, `crc check`, `shelf list`, `wake SHOW`, `shelve DRIVE`, `fans`, `temp`, `temp --hottest`.
