# hddctl

hddctl manages a Linux JBOD anime library by disk serial. It mounts ext4 data drives, combines them with mergerfs, and sets ATA standby timers with hdparm. The terminal dashboard uses fanotify for read activity, and a local SQLite catalog reports what a failed drive would take with it.

Build with `cargo build --release`.

Copy `pool.example.toml` to `pool.toml` and enter your serials and mount paths. Preview the changes with `hddctl plan`. Linux needs mergerfs, hdparm, util-linux, and e2fsprogs for disk management. Applying changes requires root. Preparing a signature-free disk also requires `prepare = true` and an explicit `--prepare` confirmation with its serial.
