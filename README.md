# hddctl

hddctl manages a pool of anime hard drives on Linux. It mounts ext4 data disks, puts idle drives into standby, wakes only the disk you need, and keeps a local catalog for searching the library, auditing missing episodes and duplicates, and tracking drive health. It ships its own FUSE pool and can plan the move from an existing mergerfs pool. The same pool and catalog are available from the command line, a terminal dashboard, and a native desktop app.

## Build

```sh
cargo build --release
```

`hddctl mount` and `views --mount` are included and need `fusermount3` at runtime.

## Plan example

```sh
hddctl --config /etc/hddctl/pool.toml plan
```

## Terminal

### Dashboard

![TUI dashboard](docs/images/tui-dashboard.png)

*TUI dashboard with four drives, awake and asleep states, temperatures, free space and recent I/O.*

### Pool plan

![Pool plan](docs/images/terminal-plan.png)

*`hddctl plan` compares the configured pool with the live disks, mounts and merged view.*

### Library and cold shelf

![Library search and cold shelf](docs/images/terminal-library.png)

*`hddctl shelf list` and `hddctl find` show the cold-shelf disk and search results for a show.*

### Audit

![Audit findings](docs/images/terminal-audit.png)

*`hddctl audit` reports storage per show, missing episodes and duplicate releases.*

### Episode gaps

![Episode gaps](docs/images/terminal-gaps.png)

*`hddctl gaps` lists missing episodes by show and season.*

### Scrub and temperature

![Scrub status and temperatures](docs/images/terminal-scrub.png)

*`hddctl scrub --status` and `hddctl temp` show the last scrub result and drive temperatures.*

## Desktop app

### Dashboard

![Desktop dashboard](docs/images/gui-dashboard.png)

*Overview with drive health, awake and asleep totals, and quick actions for library checks, missing episodes and adding a disk.*

### Disks

![Desktop disk list](docs/images/gui-disks.png)

*My drives with awake and asleep states, temperature, free space, health status and recent activity.*

### Library

![Desktop library](docs/images/gui-library.png)

*Library view with show titles, seasons, episode counts and expected count sources.*

### Audit

![Desktop audit](docs/images/gui-audit.png)

*Library check with the Missing episodes filter, showing missing episode ranges for three shows.*

### Duplicates

![Desktop duplicates](docs/images/gui-duplicates.png)

*Extra copies check for one episode, with both releases, file paths, groups and disks.*

### Counts and AniList gaps

![Desktop counts and gaps](docs/images/gui-anilist.png)

*Episode counts with manual and AniList totals, lookup buttons and the saved count list.*

### Wake and plan

![Desktop wake and plan](docs/images/gui-wake-plan.png)

*Wake a drive page with a show lookup and a read-only preview of the full pool plan.*

### Settings

![Desktop settings](docs/images/gui-settings.png)

*Preferences with playback toggles and timing and file-check settings.*

### First-run setup

![Desktop first-run setup](docs/images/gui-setup.png)

*First-run wizard for choosing the drives that hold your shows.*

## Install

### Docker

```sh
docker build -t hddctl .
docker run --rm -it --privileged --pid=host \
  -v /dev:/dev -v /sys:/sys -v /mnt:/mnt \
  -v /etc/hddctl:/etc/hddctl:ro \
  hddctl --config /etc/hddctl/pool.toml plan
```

### npm

From a checkout, the launcher downloads and verifies the matching release binary:

```sh
npx ./contrib/npm --config /etc/hddctl/pool.toml plan
```

### Release binaries and desktop app

```sh
curl -LO https://github.com/Lunoriy/hddctl/releases/download/v0.10.0/hddctl-x86_64-unknown-linux-gnu
sudo install -Dm755 hddctl-x86_64-unknown-linux-gnu /usr/local/bin/hddctl
curl -LO https://github.com/Lunoriy/hddctl/releases/download/v0.10.0/hddctl-desktop-0.10.0-x86_64.tar.gz
tar -xzf hddctl-desktop-0.10.0-x86_64.tar.gz
sudo install -Dm755 hddctl-desktop-0.10.0-x86_64/hddctl-gui /usr/local/bin/hddctl-gui
sudo install -Dm644 hddctl-desktop-0.10.0-x86_64/io.github.Lunoriy.hddctl.desktop /usr/local/share/applications/io.github.Lunoriy.hddctl.desktop
sudo install -Dm644 hddctl-desktop-0.10.0-x86_64/io.github.Lunoriy.hddctl.png /usr/local/share/icons/hicolor/128x128/apps/io.github.Lunoriy.hddctl.png
```

## Documentation

- [Commands](docs/commands.md)
- [Configuration](docs/config.md)
- [Install](docs/install.md)
- [Health and views](docs/health.md)
- [Compatibility](docs/compatibility.md)
- [Fault injection](docs/fault-injection.md)
- [Desktop app](apps/desktop/README.md)

GPL-2.0. See [LICENSE](LICENSE).
