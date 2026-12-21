# hddctl

hddctl manages a pool of anime HDDs on Linux. It mounts ext4 data disks, combines them with mergerfs, and keeps one show on one disk. It sets standby timers and wakes a disk only for the show you open.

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
| `sudo hddctl --config pool.toml selftest [--yes] [standby [DRIVE] \| smart [DRIVE] \| fuse \| views \| sampler \| sleep-hold]` | Exercise the SATA disks and built-in pool with one status per check. |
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
