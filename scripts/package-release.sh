#!/usr/bin/env bash
# Build the release asset directory and SHA256SUMS from already built binaries.
set -euo pipefail

version="${1:?usage: package-release.sh VERSION [DIST_DIR]}"
dist="${2:-dist}"

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

target_dir="${CARGO_TARGET_DIR:-target}"
name="hddctl-${version}"

rm -rf "$dist"
mkdir -p "$dist"
install -Dm755 "$target_dir/x86_64-unknown-linux-gnu/release/hddctl" "$dist/hddctl-x86_64-unknown-linux-gnu"
install -Dm755 "$target_dir/aarch64-unknown-linux-gnu/release/hddctl" "$dist/hddctl-aarch64-unknown-linux-gnu"
git archive --format=tar --prefix="${name}/" HEAD > "$dist/${name}.tar"
gzip -n -9 -c "$dist/${name}.tar" > "$dist/${name}.tar.gz"
git archive --format=zip --prefix="${name}/" HEAD > "$dist/${name}.zip"
gzip -n -9 -c README.md > "$dist/README.md.gz"

(
    cd "$dist"
    sha256sum \
        hddctl-x86_64-unknown-linux-gnu \
        hddctl-aarch64-unknown-linux-gnu \
        "${name}.tar" \
        "${name}.tar.gz" \
        "${name}.zip" \
        README.md.gz > SHA256SUMS
    test "$(wc -l < SHA256SUMS)" -eq 6
    sha256sum -c SHA256SUMS
)

ls -lh "$dist"
