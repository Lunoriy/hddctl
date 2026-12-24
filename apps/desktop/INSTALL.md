# hddctl desktop install

Install the three files from this folder:

```sh
sudo install -Dm755 hddctl-gui /usr/local/bin/hddctl-gui
sudo install -Dm644 io.github.Lunoriy.hddctl.desktop /usr/local/share/applications/io.github.Lunoriy.hddctl.desktop
sudo install -Dm644 io.github.Lunoriy.hddctl.png /usr/local/share/icons/hicolor/128x128/apps/io.github.Lunoriy.hddctl.png
```

Run `hddctl-gui`. It reads `./pool.toml`, `~/.config/hddctl/pool.toml` or `/etc/hddctl/pool.toml`, in that order.
The first-run wizard creates a config if none exists. Pass `--config PATH` to use another file.
See the repository `apps/desktop/README.md` for runtime packages and notes.
