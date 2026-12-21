# hddctl

hddctl manages a pool of anime HDDs on Linux. It mounts ext4 data disks, combines them with mergerfs, sets standby timers, and mounts one disk by show name.

![hddctl dashboard](docs/screenshots/tui.png)

```sh
cargo build --release
```

```sh
hddctl --config /etc/hddctl/pool.toml plan
```

- [Native Linux desktop](apps/desktop/README.md)
- [Commands](docs/commands.md)
- [Configuration](docs/config.md)
- [Install](docs/install.md)
- [Health and views](docs/health.md)
- [Owner's notes](docs/owners-notes.md)

GPL-2.0 — see [LICENSE](LICENSE).
