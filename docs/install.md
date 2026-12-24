# Install

[Back to README](../README.md)

## Build

Rust 1.89 or newer is required. The release binary is `target/release/hddctl`. FUSE support for `mount` and `views --mount` is built in and needs `fusermount3` (package `fuse3`) at runtime. Use `--no-default-features` to build without it.

## Desktop app

The native desktop app builds from `apps/desktop` and needs Rust 1.89 or newer. On Arch, install `base-devel`, `fontconfig`, `libglvnd`, `libxkbcommon-x11`, `wayland`, `libx11`, `libxcursor`, `libxi` and `libxrandr` with your OpenGL driver. Install `noto-fonts-cjk` for Japanese titles. AniList lookups use `curl`.

```sh
cargo build --release --locked --manifest-path apps/desktop/Cargo.toml
sudo install -Dm755 apps/desktop/target/release/hddctl-gui /usr/local/bin/hddctl-gui
sudo install -Dm644 apps/desktop/io.github.Lunoriy.hddctl.desktop /usr/local/share/applications/io.github.Lunoriy.hddctl.desktop
sudo install -Dm644 apps/desktop/io.github.Lunoriy.hddctl.png /usr/local/share/icons/hicolor/128x128/apps/io.github.Lunoriy.hddctl.png
```

The desktop tarball on each release holds the same files plus `INSTALL.md`. See [Desktop app](../apps/desktop/README.md) for pages, shortcuts and first-run setup.

## Docker

```sh
docker build -t hddctl .
docker run --rm -it --privileged --pid=host \
  -v /dev:/dev -v /sys:/sys -v /mnt:/mnt \
  -v /etc/hddctl:/etc/hddctl:ro \
  hddctl --config /etc/hddctl/pool.toml plan
```

The image runs `hddctl` as its entrypoint. Add `-it` for the dashboard and replace `plan` with any command.

## npx

The npm package is not on the npm registry yet. Run the launcher from a checkout. It runs on Node 18 or newer. It reads its version from the package, chooses the Linux x86_64 or arm64 binary, and fetches the binary and `SHA256SUMS` from the HTTPS release URL `https://github.com/Lunoriy/hddctl/releases/download/v<version>/`.

Before it runs the binary or a cached copy, it checks the binary's SHA-256 against the `SHA256SUMS` entry for that asset and version. It refuses with a clear error if the entry is missing, the checksum does not match, or the platform is unsupported. The verified binary is cached in `~/.cache/hddctl` (or `HDDCTL_CACHE_DIR`).

```sh
npx ./contrib/npm --config /etc/hddctl/pool.toml plan
```

## Packages

- PKGBUILDs in `contrib/aur`: `hddctl` builds from tagged releases, `hddctl-git` builds from `main`.
- GitHub releases include Linux x86_64 and aarch64 CLI binaries, the x86_64 desktop binary, the desktop tarball, source archives, `SHA256SUMS`, and its Sigstore bundle `SHA256SUMS.sigstore.json`.

## Verify a release

`SHA256SUMS` covers the two CLI binaries, the desktop binary, the desktop tarball, the `.tar.gz`, `.tar`, `.zip`, and `README.md.gz`. The release workflow signs it with cosign keyless signing through GitHub OIDC. Download `SHA256SUMS` and `SHA256SUMS.sigstore.json` from the release, then verify with cosign:

```sh
cosign verify-blob \
  --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github\.com/Lunoriy/hddctl/\.github/workflows/release\.yml@refs/tags/v.*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS
```

Then verify the downloaded assets against the signed checksum file:

```sh
sha256sum --ignore-missing -c SHA256SUMS
```

## systemd unit

`hddctl mount --install-systemd [--config PATH]` writes `/etc/systemd/system/hddctl-pool.service` and enables it. The unit runs `hddctl --config PATH mount`. It waits for the disk branches with `RequiresMountsFor=`, restarts on failure, and stops with `fusermount3 -u` on the merged path. It records the resolved config path and the `[fuse] read_only` setting.

`hddctl mount --remove-systemd` disables and removes the unit. Both commands print each file they write or remove.

A static example unit is in `contrib/systemd/hddctl-pool.service`.
