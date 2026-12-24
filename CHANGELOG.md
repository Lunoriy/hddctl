# Changelog

## 0.10.0 - 2026-12-24

### Working mounts and shared access

- Build FUSE support by default. The 0.9.0 release binaries, Docker image, PKGBUILDs and npm launcher shipped without it, so `hddctl mount` and `views --mount` failed.
- Add `[fuse] allow_other` so other users can reach a pool mounted by root or systemd. It is off by default.
- Give files, folders and symlinks created through a root-mounted pool to the user who created them. Parent folders created on another disk keep the owner and mode of the visible folder.
- Apply access and modification times set through the pool. They were ignored before.
- Refuse to follow a symlink that replaced a cataloged file on a branch.
- Refuse to package release binaries that lack FUSE support.
- Change the default encryption `key_file` to `/etc/hddctl/unlock.json`. If you use encryption without setting `key_file`, set it to the previous path or move the key before upgrading.
- Add `fuse3`, `cryptsetup` and `curl` to the Docker image and the PKGBUILD optional dependencies.
- Correct the npm instructions: the package is not on the registry yet.

## 0.9.0 - 2026-12-22

### Desktop app redesign

- Add a Discord-style desktop interface with a navigation rail, plain-language pages and drive cards.
- Add a first-run setup wizard and an add-a-disk flow for choosing drives and folders.
- Add library checks for missing episodes and extra copies, episode counts with AniList lookups, wake-plan previews and preferences.
- Refresh desktop screenshots and README captions for the new interface.

## 0.8.0 - 2026-12-21

### Native Linux desktop app

- Add the native `hddctl-gui` app for Wayland and X11 with pool, library, audit, wake, maintenance, migration, encryption and settings pages.
- Share pool telemetry, catalog queries and previews between the CLI and the desktop app.
- Publish `hddctl-gui-x86_64-unknown-linux-gnu` and `hddctl-desktop-0.8.0-x86_64.tar.gz` release assets. The desktop tarball holds the binary, desktop entry, icon and install note.
- Extend `SHA256SUMS` to eight assets and keep cosign signing unchanged.

## 0.7.0 - 2026-12-21

### AniList expected counts

- Add `hddctl anilist sync [--apply]` to fetch expected episode counts from the AniList GraphQL API.
- Dry-run by default. `--apply` writes the catalog, and manual `hddctl set-count` values always win.
- Cache AniList responses in `<catalog>.anilist-cache.json`.
- Advance the catalog schema to version 10 with a count source column.

## 0.6.0 - 2026-12-21

### Sonarr and qBittorrent compatibility

- Support same-branch hardlink and rename.
- Return `EXDEV` for hardlink and rename across branches.
- Support `fallocate` in the FUSE pool.
- Add `docs/compatibility.md`.

### Crash safety and fault injection

- Keep catalog and pool state consistent after `kill -9`.
- Add deterministic fault injection with `HDDCTL_FAULT` and dm targets.
- Add `docs/fault-injection.md`.

### Catalog schema

- Advance the catalog schema to version 9 with inode and link counts.

### npm launcher and release verification

- Add an npm launcher for Node 18+ that selects the platform binary, downloads it over HTTPS from the matching release, and verifies its SHA-256 against `SHA256SUMS`.
- Publish `SHA256SUMS` covering all six release assets and sign it with cosign keyless signing through GitHub OIDC. Publish the bundle as `SHA256SUMS.sigstore.json`.

## 0.5.0 - 2026-12-21

### Catalog reads, encryption, and backup

- Read the FUSE pool from the local catalog first, without waking idle disks.
- Store MKV and MP4 container headers in the catalog, so `hddctl audit` needs no awake disk.
- Add LUKS2 encryption for pool data disks.
- Back up the catalog and `pool.toml` on each data disk, and add `hddctl recover --from <path>` to rebuild the local state.

## 0.4.0 - 2026-12-21

### Migration planner

- Add `hddctl migrate --dry-run` to plan the move from a mergerfs pool to the built-in pool.
- Read mergerfs branches and options from `/proc/mounts`, or use `--branches PATH,PATH`. Add `--json`.
- Check branch filesystem, size, free space, mount state, and config entry. Refuse unconfigured branches, full disks, duplicate paths, and overfilled disks.
- Group shows as clean, split, or pinned under `allocation = "show"`, order moves by bytes, and list steps with rollback notes.
- Change no files, mounts, or config. Skip sleeping disks without probing and use the catalog index for their placement.
- `--apply` is reserved and exits with code 2 and `not implemented yet`.

## 0.3.0 - 2026-12-21

### Hardware selftest

- Add `hddctl selftest` to exercise standby wake time, SMART, the built-in FUSE pool, views, I/O sampling, and sleep hold.
- Print one status line per check. Unavailable checks print `skip` and do not fail the command.

### Show placement and wake on open

- Add `[fuse] allocation = "show"` to keep each new `category/show` directory on one disk. Files in that show use the same disk, and a full pinned disk returns `ENOSPC`.
- Add `[fuse] wake_on_open` and `wake_timeout_seconds`. Opening a cached file wakes only its disk, directory listings stay passive, and a timeout returns `EIO` without blocking other opens.

### Library audit

- Add read-only `hddctl audit` with `--missing`, `--duplicates`, `--broken`, `--upgrades`, `--storage`, `--fixable`, and `--json`.
- Read only the catalog and cached MKV/MP4 header signatures. Never open library files and never probe sleeping disks. Suspended disks are marked `skipped, disk asleep`.

### Habits, binge cache, scrub, and eBPF

- Add `habit_spin_up` and `habit_lead_minutes` to learn viewing times separately for weekdays and weekends, then wake the right disk before playback.
- Add `binge_cache`, `binge_cache_path`, and `binge_cache_max_bytes`. `watch` prefetches coming episodes, `watch --play` uses the cache, and old complete files are evicted first.
- Extend `scrub` with a per-disk cursor, `cycle_days`, `rate_mbps`, low I/O priority, a pause while pool reads are active, an idle grace period, and skipping sleeping disks. Add `scrub --once` and `scrub --status`.
- Add the `contrib/bpftrace/disk-io.bt` eBPF script for per-disk read and write heat, with `/proc/diskstats` as fallback. Show the active heat source in the dashboard and keep cached temperature and SMART data for sleeping disks.
- Add SMART trend history and ntfy alerts, confirmed disk intake with udev, `views --mount`, `lose`, `wrapped`, and the temperature/fan helpers.

## 0.2.0 - 2026-12-21

- Add the built-in FUSE pool, `mount`, and writable union views.
- Add `doctor`, systemd unit install/remove, and read-only symlink view generation.

## 0.1.0 - 2026-12-21

- Initial pool planning, mounting, catalog, playback, and terminal dashboard release.
