# hddctl desktop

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

The app tries `./pool.toml`, then `/etc/hddctl/pool.toml`. Load any existing TOML file in Settings. The app uses your session permissions. Device commands can require additional privileges. The shared sampler falls back to `/proc/diskstats` without privileged bpftrace. Run `hddctl watch` separately for periodic SMART samples and prefetching.

[Design and shortcuts](../../docs/design/gui.md) · [Configuration](../../docs/config.md)
