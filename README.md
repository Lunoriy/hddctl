# hddctl

hddctl manages a pool of anime HDDs on Linux. It mounts ext4 data disks, combines them with mergerfs, keeps one show on one disk, and sets standby timers. The `habit_spin_up` and `habit_lead_minutes` keys schedule wakes ahead of recurring local viewing hours, learned separately for weekdays and weekends.

![hddctl dashboard](docs/screenshots/tui.png)

The dashboard shows each disk's spin state, temperature, free space, and read and write heat over the last three minutes. `watch` records opens, SMART samples, and I/O. `scrub` rechecks file hashes beside `watch` so bitrot does not wait for a full verify. `lose` prints what a failed disk would take with it, and `wrapped` summarizes a year of disk activity.

## Build

```sh
cargo build --release
```

The binary is `target/release/hddctl`. Add `--features fuse` to enable `mount` and `views --mount`.

## Commands

| Command | What it does |
| --- | --- |
| `plan` | Compare `pool.toml` with the live disks and merged view. |
| `apply` | Mount disks, update mergerfs, and set standby timers. Needs root. `--dry-run` prints the plan; `--prepare SERIAL` confirms formatting a new disk. |
| `mount` | Mount the built-in FUSE pool. `--install-systemd [--config PATH]` writes and enables the systemd unit; `--remove-systemd` disables and removes it. |
| `doctor` | Print a read-only checklist of configured disks, mergerfs, the pool mount, and config errors. |
| `watch` | Follow reads on the merged view and run playback tasks. |
| `lose DRIVE` | Report what a disk failure would lose and write a dated re-download list. |
| `intake event` / `intake confirm SERIAL` | Handle a new disk from udev and approve it. |
| `scrub` | Check file hashes over the configured cycle with low I/O priority. |
| `find TEXT` | Search titles, filenames, and release groups in the catalog. |
| `health` | Check SMART trends and send alerts to the configured ntfy topic. |
| `wrapped` | Summarize a UTC year of reads, opens, binges, and unused shows. |
| `views` | Build the symlink view tree (`--mount` serves it over FUSE). |
| `tui` | Open the dashboard. |

Also available: `scan`, `verify`, `dupes`, `gaps`, `set-count`, `crc check`, `shelf list`, `wake SHOW`, `shelve DRIVE`, `fans`, `temp --hottest`.

## Configuration

Copy `pool.example.toml` to `pool.toml` and list each disk by serial. Relative paths resolve beside the config file. The default path is `./pool.toml`; pass `--config FILE` to use another path, such as `/etc/hddctl/pool.toml`. See `contrib/udev/` for the intake rule and service.

Linux tools used at runtime: `mergerfs`, `hdparm`, `lsblk`, `mount`, `umount`, `mkfs.ext4`, `wipefs`, `smartctl`, and `fusermount3` for FUSE views.

For the built-in FUSE pool, set `[fuse]` keys `enabled`, `allocation = "most-free"`, `read_only`, and `hide_branches`. Then mount it with `hddctl --config pool.toml mount`.

- `binge_cache`, `binge_cache_path`, and `binge_cache_max_bytes` configure the next-two-episode cache. Use `watch --play PATH` to play from it.
- `scrub.idle_grace_seconds` sets how long pool reads must be quiet before scrub resumes. `scrub --status` shows the current state.
- The dashboard uses `contrib/bpftrace/disk-io.bt` with root and bpftrace, and labels the active source when it falls back to `/proc/diskstats`.
- `temp`, `health`, and the dashboard show cached readings for sleeping drives without opening their hardware sensors.

## Docker

```sh
docker build -t hddctl .
docker run --rm -it --privileged --pid=host \
  -v /dev:/dev -v /sys:/sys -v /mnt:/mnt \
  -v /etc/hddctl:/etc/hddctl:ro \
  hddctl --config /etc/hddctl/pool.toml plan
```

The image runs `hddctl` as its entrypoint. Add `-it` for the dashboard and replace `plan` with any command.

## npx

No install step is needed. The launcher downloads the release binary for your platform into `~/.cache/hddctl` on first run.

```sh
npx hddctl --config /etc/hddctl/pool.toml plan
```

## Packages

- AUR: `hddctl` tracks tagged releases, `hddctl-git` tracks `main`.
- GitHub releases include Linux x86_64 and aarch64 binaries and source archives.
