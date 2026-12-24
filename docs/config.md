# Configuration

[Back to README](../README.md)

Copy `pool.example.toml` to `pool.toml` and list each disk by serial. Relative paths resolve beside the config file. The default path is `./pool.toml`; pass `--config FILE` to use another path, such as `/etc/hddctl/pool.toml`. See `contrib/udev/` for the intake rule and service.

## Top-level keys

| Key | Meaning |
| --- | --- |
| `merged` | Path to the merged pool view. Required. |
| `catalog` | Catalog database file. Default `catalog.sqlite3`. Keep it outside the library disks so `audit` can read it while they sleep. Scans and pool writes record container headers with duration, video codec and resolution, and audio and subtitle track counts and languages. Older catalog entries still support filename and size checks until rescanned. |
| `views` | Symlink view tree path. Default `views`. |
| `cold_shelf_days` | Days before idle cataloged disks leave the pool on apply. Default `30`. Set `0` to disable the idle rule. |
| `binge_cache` | When `true`, `watch` prefetches coming episodes and `watch --play` uses the cache. Default `false`. |
| `binge_cache_path` | Cache directory for prefetched episodes. Relative paths resolve beside the config file. Default `binge-cache`. Put it on a fast disk outside the pool. |
| `binge_cache_max_bytes` | Cache size cap in bytes. Default `17179869184` (16 GiB). Must be positive when `binge_cache` is enabled. |
| `playback_state` | Playback state file. Default `playback-state.json`. |
| `habit_spin_up` | When `true`, `watch` wakes disks before your usual viewing time, learned separately for weekdays and weekends. Default `false`. |
| `habit_lead_minutes` | Wake lead time in minutes. Range `1` to `60`. Default `3`. |
| `ntfy_topic` | ntfy URL for health alerts and intake requests. Optional. |
| `intake_mount_root` | Parent directory for drives added by intake. Default `/mnt/hddctl`. |

## Scrub settings

`[scrub]` sets `rate_mbps` (default `25`), `cycle_days` (default `28`), and `idle_grace_seconds` (default `15`). All three values must be positive. Pool reads must be quiet for `idle_grace_seconds` before scrub resumes.

## FUSE settings

For the built-in FUSE pool, set `[fuse]` keys `enabled`, `allocation`, `read_only`, `hide_branches`, `allow_other`, `passthrough`, `wake_on_open`, `wake_timeout_seconds`, and `rescan_hour`. Then mount it with `hddctl --config pool.toml mount`.

The defaults are `enabled = false`, `allocation = "most-free"`, `read_only = false`, `hide_branches = true`, and `allow_other = false`.

- `allocation = "show"` places each new `category/show` directory on the disk with the most available space. New files and subdirectories under that show use its disk. Loose files still use most-free placement. The mount logs each new pin and returns `ENOSPC` if the pinned disk is full.
- `allow_other = true` lets users other than the one running `hddctl mount` use the pool. Set it when the pool is mounted as root, for example by the systemd unit, and Jellyfin, Sonarr or your own account needs access. Normal file permissions apply, and new files belong to the user who creates them. The pool root belongs to root, so create top-level folders with `sudo` and `chown` them. Keep the branch mounts out of reach of other users, for example with `chmod 700` on their parent directory, because the pool acts on branch paths as root. A mount started without root also needs `user_allow_other` in `/etc/fuse.conf`.
- `hddctl migrate --dry-run` plans the change from mergerfs to this built-in pool. It reads the current mergerfs mount options from `/proc/mounts` and uses `[fuse] allocation = "show"` as the target placement rule. The plan never edits `pool.toml`; it lists the write as a step with a rollback note. `hddctl migrate --apply --yes` executes the moves through branch paths and keeps the mergerfs mount untouched. Its journal is `/var/lib/hddctl/migrate-journal.json`; set `HDDCTL_MIGRATE_JOURNAL` to use another path. `minfreespace` from the mergerfs options is the minimum free space kept on each target disk.
- Browsing (`readdir`, `lookup`, `getattr`, `readlink`, `access`) is answered from the SQLite catalog and does not touch branch paths. Writes through the pool update the catalog in the same SQLite transaction and roll back on failure. When a written file is flushed or released, its container header is read and stored in the catalog row; a header read failure keeps the file and stores `no header` with the reason.
- `wake_on_open` defaults to `false`. When enabled, `open()` of a file wakes only that file's disk. Metadata and directory listings remain passive. `wake_timeout_seconds` must be positive and defaults to `30`. An open returns `EIO` if the disk fails to become ready in time.
- `passthrough` defaults to `"auto"` and accepts `"auto"` or `"off"`. `"auto"` uses FUSE passthrough when the kernel is 6.9 or newer and offers `FUSE_PASSTHROUGH`. It needs kernel 6.9 or newer. When the kernel does not support it, the mount logs one line and serves reads and writes through userspace. `"off"` never requests passthrough. Passthrough only changes file data I/O; catalog metadata, placement, read-only checks, wake on open, header refresh on close, and snapshot refresh still apply. Set it to `"off"` to force userspace I/O.
- `rescan_hour` is optional, range `0` to `23`, and off when unset. Setting it makes `hddctl mount --install-systemd` install and enable `hddctl-rescan.timer`, which runs `hddctl catalog rescan` once a night at that hour. The top-level key `catalog_rescan_hour` is also accepted.

## Catalog snapshots

`hddctl` writes a backup on each awake data disk under `<mount>/.hddctl/`: `catalog.snapshot` (a versioned SQLite copy of the catalog) and `pool.toml` (a copy of the config file). It writes a temporary file and renames it into place, so an interrupted write does not replace the previous backup.

Snapshots refresh after catalog changes (`scan`, `catalog rescan`, FUSE writes), before sleep or shelve, and on clean mount or shutdown when the disk is awake. Standby disks are skipped and never woken for a backup. Locked or unmapped encrypted disks are skipped without unlocking. Restore with `hddctl recover --from PATH`; see [Commands](commands.md#catalog-backup-and-recovery).

## Encryption settings

`[encryption]` supports `enabled` (default `false`) and `key_file`. The default `key_file` is `/etc/hddctl/unlock.json`. Keep the key on the system SSD. Relative paths resolve beside `pool.toml`.

```json
{"version": 1, "passphrases": {"default": "generated-passphrase", "SERIAL": "optional-disk-override"}}
```

The exact serial entry takes precedence over `default`. Use a root-owned regular file with mode `0600`. Setup creates its key directory with mode `0700` if needed. Keep a secure backup of the key file.

Encrypted drives are selected by serial and mounted through `/dev/mapper/hddctl-<serial>`. Use serials containing ASCII letters, digits, periods, underscores, or hyphens. Apply unlocks active drives before mounting them. With FUSE wake-on-open, opening a cataloged file can unlock and mount its disk on demand. Run `apply` and scan new branches to populate the catalog first.

## Drives

Add one `[[drives]]` table for each disk.

| Key | Meaning |
| --- | --- |
| `name` | Short drive name. |
| `serial` | Disk serial number. |
| `mount` | Mount path for the disk. |
| `uuid` | Optional disk UUID. |
| `label` | Optional filesystem label. |
| `prepare` | Allow formatting a signature-free disk after `--prepare SERIAL` confirms it. Default `false`. |
| `idle_timeout` | ATA `hdparm -S` code. Default `120` (10 minutes). Set `0` to disable the timer. `254` is invalid. |

## View studios

`[view_studios]` maps show names to studios for releases without an explicit studio tag. For example: `Frieren = "Madhouse"`.

## Runtime tools

Linux tools used at runtime: `mergerfs`, `hdparm`, `lsblk`, `mount`, `umount`, `mkfs.ext4`, `wipefs`, `smartctl`, `fusermount3` for the built-in pool and FUSE views, `cryptsetup` for encryption, and `curl` for AniList lookups and ntfy alerts.
