# hddctl

hddctl manages a Linux JBOD anime library by disk serial. It mounts ext4 data drives, combines them with mergerfs using `category.create=epmfs`, and sets ATA standby timers with hdparm. The terminal dashboard uses fanotify for read activity, and a local SQLite catalog reports what a failed drive would take with it.

Build with `cargo build --release`.

Copy `pool.example.toml` to `pool.toml` and enter your serials and mount paths. Preview the changes with `hddctl plan`. Linux needs mergerfs, hdparm, util-linux, and e2fsprogs for disk management. Applying changes requires root. Preparing a signature-free disk also requires `prepare = true` and an explicit `--prepare` confirmation with its serial.

Run `hddctl watch` as root to track opens on the merged view. After 30 idle days by default, `apply` leaves unmounted cataloged disks on the cold shelf. Use `wake <show>` to mount one disk for a show and `shelve <drive>` to put it back manually.

Enable `binge_cache` to advise read-ahead for the next two episodes on already active mounts. Enable `habit_spin_up` to wake one likely disk before a consistent weekday viewing window.

`dupes`, `gaps`, and `lose` support `--json`. Episode numbers without a season use season 1. Set an expected count with `set-count` and use `--season` for another season. Loss reports save a dated re-download list beside the catalog. A separate encode can keep an episode available while its lost release still needs re-downloading. File copies match by cataloged size and a shared path, anime filename, or CRC32 tag.

`crc check` compares a file with its filename tag. `crc check --all` checks tagged catalog entries and reports unmounted disks.

For disk intake, install the rule from `contrib/udev/` in `/etc/udev/rules.d/` and the service in `/etc/systemd/system/`. The service uses `/usr/local/bin/hddctl` and `/etc/hddctl/pool.toml`. Set `ntfy_topic` to enable approval notifications. Approve an arrival locally with the `intake confirm` command from its notification. Confirmed drives are saved in `pool.toml`.

`scan` establishes BLAKE3 baselines. `verify` compares file bytes with the catalog and `user.hddctl.blake3`. Run `scrub` alongside `watch` to spread checks on active, mounted disks over the configured cycle. `find` and `shelf list` read the local catalog with disks unmounted.

`watch` records SMART, disk I/O, and playback history. `health` checks SMART trends with `smartctl` and uses the configured ntfy topic for new act alerts. The TUI uses bpftrace when available and falls back to `/proc/diskstats`. `wrapped` summarizes recorded activity for a UTC year.

`fans` writes a fan2go stub. Bind the curve to your fan channels before enabling it. `temp --hottest` prints millidegrees Celsius and exits with an error when no awake drive supplies a reading.

`hddctl views` refreshes a symlink tree beside `pool.toml` at `views/` by default. The views use numbered seasons and recorded playback starts. Add local studio names under `[view_studios]` or rescan files tagged with `user.hddctl.studio`. `catalog.json` lists the cataloged sizes and availability of link targets.

Build with `cargo build --release --features fuse` to serve the tree with `hddctl views --mount`. Refresh it from another terminal with `hddctl views` and stop it with `fusermount3 -u views`. The FUSE directories are read-only. Following a symlink uses the pool's own permissions.
