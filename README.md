# hddctl

hddctl manages a Linux JBOD anime library by disk serial. It mounts ext4 data drives, combines them with mergerfs using `category.create=epmfs`, and sets ATA standby timers with hdparm. The terminal dashboard uses fanotify for read activity, and a local SQLite catalog reports what a failed drive would take with it.

Build with `cargo build --release`.

Copy `pool.example.toml` to `pool.toml` and enter your serials and mount paths. Preview the changes with `hddctl plan`. Linux needs mergerfs, hdparm, util-linux, and e2fsprogs for disk management. Applying changes requires root. Preparing a signature-free disk also requires `prepare = true` and an explicit `--prepare` confirmation with its serial.

Run `hddctl watch` as root to track opens on the merged view. After 30 idle days by default, `apply` leaves unmounted cataloged disks on the cold shelf. Use `wake <show>` to mount one disk for a show and `shelve <drive>` to put it back manually.

Enable `binge_cache` to advise read-ahead for the next two episodes on already active mounts. Enable `habit_spin_up` to wake one likely disk before a consistent weekday viewing window.
