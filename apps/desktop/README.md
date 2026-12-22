# hddctl desktop

The desktop app is a native Linux window for the same pool and catalog as the CLI. A narrow rail opens four areas: Home, Library, Care and Settings. The second column lists the pages in that area, and the right pane shows one task at a time.

| Area | Pages |
| --- | --- |
| Home | Overview, My drives, Wake a drive |
| Library | My shows, Library check, Missing episodes, Episode counts |
| Care | File care, Move library, Drive protection |
| Settings | Preferences, Settings file |

On first run, and from Add a disk, a three-step wizard chooses drives, chooses folders and reviews the change before saving. Confirmations and online lookups (AniList counts) show their result in plain language.

## Shortcuts

- `Ctrl+1` to `Ctrl+8`: Overview, My shows, Library check, Wake a drive, File care, Move library, Drive protection, Preferences.
- `Ctrl+F`: search in the library, audit, wake, missing episodes and counts pages.
- `Ctrl+R`: refresh data; on Preferences and Settings file it reopens the file when nothing is unsaved.
- `Ctrl+S`: save changes on Preferences or Settings file.
- `Ctrl+Q`: close the window, with a confirmation when an action runs or changes are unsaved.

## Install and run

On Arch, use stock `rust`, `base-devel`, `fontconfig`, `libglvnd`, `libxkbcommon-x11`, `wayland`, `libx11`, `libxcursor`, `libxi` and `libxrandr` with your OpenGL driver. Install `noto-fonts-cjk` for Japanese titles. See [runtime tools](../../docs/config.md#runtime-tools). AniList uses `curl`.

From the repository root, run the native app or install it with its launcher.

```sh
cargo run --locked --manifest-path apps/desktop/Cargo.toml -- --config /etc/hddctl/pool.toml
```

```sh
cargo build --release --locked --manifest-path apps/desktop/Cargo.toml
sudo install -Dm755 apps/desktop/target/release/hddctl-gui /usr/local/bin/hddctl-gui
id=io.github.Lunoriy.hddctl
sudo install -Dm644 apps/desktop/$id.desktop /usr/local/share/applications/$id.desktop
sudo install -Dm644 apps/desktop/$id.png /usr/local/share/icons/hicolor/128x128/apps/$id.png
```

The app tries `./pool.toml`, then `$XDG_CONFIG_HOME/hddctl/pool.toml` (or `~/.config/hddctl/pool.toml`), then `/etc/hddctl/pool.toml`. Pass `--config FILE` to use another file, or load or create one from Settings. The app uses your session permissions. Device commands can require additional privileges. The shared sampler falls back to `/proc/diskstats` without privileged bpftrace. Run `hddctl watch` separately for periodic SMART samples and prefetching.

[Design](../../docs/design/gui.md) · [Configuration](../../docs/config.md) · [Install](../../docs/install.md)
