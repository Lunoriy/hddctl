# Health and views

[Back to README](../README.md)

This page covers intake, scrub, SMART checks, fans, and views. See [Configuration](config.md) for related keys and [Commands](commands.md) for the command list.

## Intake

The udev rule `contrib/udev/90-hddctl-intake.rules` starts `hddctl-intake@%k.service` when a disk appears. The service runs `hddctl --config /etc/hddctl/pool.toml intake event /dev/%I`.

`intake event` identifies the disk by its serial. A configured drive wakes unless it is on the cold shelf. A new disk sends an ntfy request to `ntfy_topic`. Run `intake confirm SERIAL` within 24 hours to approve it. Confirmation checks that the same disk is still attached, adds a `dN` entry under `intake_mount_root` to `pool.toml`, and applies the plan with that serial confirmed. A failed notification cannot be confirmed.

## Scrub

`scrub` checks cataloged files against stored BLAKE3 hashes. It sets low CPU and idle I/O priority. It watches pool read counters and recent playback, and it pauses while reads are active. After reads stop, it waits `[scrub] idle_grace_seconds` before it resumes. It skips disks that are not awake. It keeps a cursor per disk and spreads work over `[scrub] cycle_days`. `rate_mbps` limits read speed. `scrub --once` runs one pass and exits; `scrub --status` prints the current state. A changed file produces a report, and `verify` sends an ntfy alert when it finds changed bytes.

## SMART

`watch` samples SMART data in the background. `health` does one check and prints a line for each disk with `ok`, `watch`, or `act` and the reasons. It never opens SMART or hardware temperature sensors on a sleeping disk. For a sleeping disk, it shows the last cached SMART sample, temperature, and power-on hours. It tracks reallocated sectors, interface CRC errors, start-stop and load-cycle growth, and median temperature drift. When a disk enters `act`, `hddctl` sends one ntfy message to `ntfy_topic`.

The dashboard also uses cached temperature readings for sleeping drives. It names the heat source in its title: `bpftrace` when running as root with bpftrace, or `/proc/diskstats` when it falls back. The bpftrace script is `contrib/bpftrace/disk-io.bt`.

## Fans

`temp` prints live or cached temperature for each drive and marks sleeping drives. It reads a hardware sensor only after `hdparm` reports the disk active. `temp --hottest` prints the hottest awake drivetemp sensor in millidegrees Celsius and writes sleeping-drive lines to stderr. It prints a message to stderr when no awake sensor has a reading.

`fans` writes a fan2go sensor and curve stub to `contrib/fan2go/fan2go.yaml` by default. The stub runs `hddctl temp --hottest` as a command sensor. `fans` refuses to overwrite an existing file. Set the hardware binding from `contrib/fan2go/fan2go.yaml.example` yourself.

## Views

`views` writes a symlink tree at the configured `views` path (default `views`). It groups files under `by-studio`, `by-season`, `unwatched`, and `by-quality`. It marks drives that are not mounted as unavailable in `catalog.json`. It refuses an output directory it does not own and paths that overlap the pool.

`views --mount` needs a build with `--features fuse`. It serves the tree as a read-only FUSE mount. `views` refreshes the tree through a new generation directory and leaves real files alone.
