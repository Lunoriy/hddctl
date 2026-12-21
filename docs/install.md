# Install

[Back to README](../README.md)

## Build

The release binary is `target/release/hddctl`. Add `--features fuse` to enable `mount` and `views --mount`.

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

No install step is needed. The launcher downloads the release binary for your platform into `~/.cache/hddctl` on first run.

```sh
npx hddctl --config /etc/hddctl/pool.toml plan
```

## Packages

- AUR: `hddctl` tracks tagged releases, `hddctl-git` tracks `main`.
- GitHub releases include Linux x86_64 and aarch64 binaries and source archives.

## systemd unit

`hddctl mount --install-systemd [--config PATH]` writes `/etc/systemd/system/hddctl-pool.service` and enables it. The unit runs `hddctl --config PATH mount`. It waits for the disk branches with `RequiresMountsFor=`, restarts on failure, and stops with `fusermount3 -u` on the merged path. It records the resolved config path and the `[fuse] read_only` setting.

`hddctl mount --remove-systemd` disables and removes the unit. Both commands print each file they write or remove.

A static example unit is in `contrib/systemd/hddctl-pool.service`.
