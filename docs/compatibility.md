# Compatibility

[Back to README](../README.md)

These notes cover the built-in FUSE pool with `[fuse] allocation = "show"`. They do not apply to a mergerfs mount.

## Access for services

Sonarr, qBittorrent and Jellyfin usually run as their own users. Set `[fuse] allow_other = true` when the pool is mounted by root or by the systemd unit. See [Configuration](config.md#fuse-settings).

## Sonarr

Set the Sonarr root folder to the library path in the pool, such as `/pool/tv`. Set the qBittorrent download path to `/pool/downloads`. Both paths must be inside the same FUSE mount.

Under `allocation = "show"`, each `category/show` folder is pinned to one disk. A hardlink or rename can only work when the download and library paths are on the same branch. To keep them together, create both show folders on the same disk once (`downloads/Show` and `tv/Show`). The pool then uses those existing pins.

Sonarr settings that work on one branch:

- Settings → Media Management → File Management → Use Hardlinks instead of Copy: on.
- Settings → Media Management → File Management → Import Extra Files: optional; extra files follow the same rename rules.
- Root Folder: `/pool/tv` (or `/pool/anime`), inside the pool mount.

If the download and library show folders are on different branches, `link()` and `rename()` return `EXDEV`. To import that show, turn off Use Hardlinks instead of Copy and let Sonarr copy or move the file, or put the download and library folders on the same disk. A cross-branch rename does not copy data. hddctl keeps the rename atomic and returns `EXDEV`, because a copy plus delete is not atomic and `allocation = "show"` requires the show to stay on one disk.

## qBittorrent

- Options → Downloads → Default Save Path: `/pool/downloads`, inside the FUSE mount.
- Options → Downloads → Pre-allocate disk space for all files: on or off. Both work. `fallocate`, `posix_fallocate`, and `ftruncate` sparse files keep the requested size on the branch.
- Options → Downloads → Keep incomplete torrents in: leave it inside the pool if Sonarr must import by hardlink. A path on the system SSD makes the final import a copy across filesystems.

Do not point qBittorrent at a raw branch path such as `/mnt/d1/downloads`. Writes on a branch bypass the catalog and snapshot until a rescan, and a hardlink from a branch path to the pool path crosses mount points.

## Jellyfin

Point Jellyfin libraries at `/pool/tv` and `/pool/anime`, inside the FUSE mount.

- Dashboard → Libraries → Enable real time monitoring: on. It receives inotify events for creates, writes, renames, and deletes made through the pool mount.
- Workaround for changes made outside the pool: Dashboard → Scheduled Tasks → Scan Media Library, set to run periodically. To trigger a scan right after an external change, use Dashboard → Scan All Libraries, or call `POST /Library/Refresh` with a Jellyfin API key.

## inotify limit

A FUSE mount does not forward inotify events for changes made on the underlying branch filesystem. For example, writing `/mnt/d1/tv/Show/episode.mkv` directly does not notify a watch on `/pool/tv/Show`. Linux sends inotify events for the mounted filesystem, not for the backing files behind the FUSE server. hddctl cannot forward these events to a watch on the mount.

The limit applies to changes made outside the pool, such as a manual copy onto a mounted disk. Changes made through the pool mount do generate inotify events. Use a periodic Jellyfin library scan, or trigger `/Library/Refresh`, when files are changed on a branch path.

## AniList counts

`hddctl anilist sync` fills expected episode counts from AniList; `hddctl gaps` and `hddctl audit --missing` use manual `set-count` values and synced counts together. A manual count always wins over a synced count.

## Passthrough

FUSE passthrough needs kernel 6.9 or newer. When the kernel does not offer it, the pool uses userspace I/O and the compatibility rules above stay the same.
