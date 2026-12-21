# Health and views

[Back to README](../README.md)

This page covers intake, scrub, SMART checks, fans, and views. See [Configuration](config.md) for related keys and [Commands](commands.md) for the command list.

## Intake

The udev rule `contrib/udev/90-hddctl-intake.rules` starts `hddctl-intake@%k.service` when a disk appears. The service runs `hddctl --config /etc/hddctl/pool.toml intake event /dev/%I`.

`intake event` identifies the disk by its serial. A configured drive wakes unless it is on the cold shelf. A new disk sends an ntfy request to `ntfy_topic`. Run `intake confirm SERIAL` within 24 hours to approve it. Confirmation checks that the same disk is still attached, adds a `dN` entry under `intake_mount_root` to `pool.toml`, and applies the plan with that serial confirmed. A failed notification cannot be confirmed.

## Scrub

`scrub` checks cataloged files against stored BLAKE3 hashes. It sets low CPU and idle I/O priority. It pauses while `watch` reports reads on the disk. It keeps a cursor per disk and spreads work over `[scrub] cycle_days`. `rate_mbps` limits read speed. `scrub --once` runs one pass and exits. A changed file produces a report, and `verify` sends an ntfy alert when it finds changed bytes.

## SMART

`watch` samples SMART data in the background. `health` does one check and prints a line for each disk with `ok`, `watch`, or `act` and the reasons. It skips disks that are asleep. It tracks reallocated sectors, interface CRC errors, start-stop and load-cycle growth, and median temperature drift. When a disk enters `act`, `hddctl` sends one ntfy message to `ntfy_topic`.

## Fans

`temp --hottest` prints the hottest awake drivetemp sensor in millidegrees Celsius. It reads a sensor only after `hdparm` reports the disk active. It exits non-zero when no awake sensor has a reading.

`fans` writes a fan2go sensor and curve stub to `contrib/fan2go/fan2go.yaml` by default. The stub runs `hddctl temp --hottest` as a command sensor. `fans` refuses to overwrite an existing file. Set the hardware binding from `contrib/fan2go/fan2go.yaml.example` yourself.

## Views

`views` writes a symlink tree at the configured `views` path (default `views`). It groups files under `by-studio`, `by-season`, `unwatched`, and `by-quality`. It marks drives that are not mounted as unavailable in `catalog.json`. It refuses an output directory it does not own and paths that overlap the pool.

`views --mount` needs a build with `--features fuse`. It serves the tree as a read-only FUSE mount. `views` refreshes the tree through a new generation directory and leaves real files alone.
