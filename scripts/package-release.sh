#!/usr/bin/env bash
# Build the release asset directory and SHA256SUMS from already built binaries.
set -euo pipefail

version="${1:?usage: package-release.sh VERSION [DIST_DIR]}"
dist="${2:-dist}"

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

target_dir="${CARGO_TARGET_DIR:-target}"
desktop_target_dir="${DESKTOP_TARGET_DIR:-apps/desktop/target}"
name="hddctl-${version}"
desktop_name="hddctl-desktop-${version}-x86_64"

for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    if grep -aqF "build hddctl with --features fuse to mount the pool" "$target_dir/$target/release/hddctl"; then
        echo "$target binary was built without FUSE support" >&2
        exit 1
    fi
done

rm -rf "$dist"
mkdir -p "$dist"
install -Dm755 "$target_dir/x86_64-unknown-linux-gnu/release/hddctl" "$dist/hddctl-x86_64-unknown-linux-gnu"
install -Dm755 "$target_dir/aarch64-unknown-linux-gnu/release/hddctl" "$dist/hddctl-aarch64-unknown-linux-gnu"
install -Dm755 "$desktop_target_dir/release/hddctl-gui" "$dist/hddctl-gui-x86_64-unknown-linux-gnu"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$desktop_name"
install -Dm755 "$desktop_target_dir/release/hddctl-gui" "$stage/$desktop_name/hddctl-gui"
install -Dm644 apps/desktop/io.github.Lunoriy.hddctl.desktop "$stage/$desktop_name/io.github.Lunoriy.hddctl.desktop"
install -Dm644 apps/desktop/io.github.Lunoriy.hddctl.png "$stage/$desktop_name/io.github.Lunoriy.hddctl.png"
install -Dm644 apps/desktop/INSTALL.md "$stage/$desktop_name/INSTALL.md"
tar --sort=name --mtime='UTC 2020-01-01' --owner=0 --group=0 --numeric-owner -C "$stage" -cf - "$desktop_name" | gzip -n -9 -c > "$dist/${desktop_name}.tar.gz"
git archive --format=tar --prefix="${name}/" HEAD > "$dist/${name}.tar"
gzip -n -9 -c "$dist/${name}.tar" > "$dist/${name}.tar.gz"
git archive --format=zip --prefix="${name}/" HEAD > "$dist/${name}.zip"
gzip -n -9 -c README.md > "$dist/README.md.gz"

(
    cd "$dist"
    sha256sum \
        hddctl-x86_64-unknown-linux-gnu \
        hddctl-aarch64-unknown-linux-gnu \
        hddctl-gui-x86_64-unknown-linux-gnu \
        "${desktop_name}.tar.gz" \
        "${name}.tar" \
        "${name}.tar.gz" \
        "${name}.zip" \
        README.md.gz > SHA256SUMS
    test "$(wc -l < SHA256SUMS)" -eq 8
    sha256sum -c SHA256SUMS
)

ls -lh "$dist"
