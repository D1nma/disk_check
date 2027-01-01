#!/usr/bin/env bash
# Turn the *.sha256 files of a release directory into SHA256SUMS, after
# checking that the release is safe to publish. Used by release.yml.
#
#   PUBLISH_RUST=true RUST_SWITCH=true scripts/release-sums.sh <dir> <tag>
#
# RUST_SWITCH=true adds disk-explorer-rust-switch, the file that makes the Go
# bridge replace itself with Rust (internal/updater/migrate.go). It needs
# PUBLISH_RUST=true and every binary of the move. Default: nothing changes for
# Go installations.
set -euo pipefail

dir="${1:?usage: $0 <dir> <tag>}"
tag="${2:?usage: $0 <dir> <tag>}"
switch=disk-explorer-rust-switch

die() { printf 'release-sums: %s\n' "$*" >&2; exit 1; }

cd "$dir"
shopt -s nullglob
[[ ! -e "$switch" ]] || die "$switch must only come from this script"

# test-update-url lets an environment variable choose the download server.
for f in disk-explorer-rust-*; do
  if [[ "$f" != *.sha256 ]] && grep -aq DISK_EXPLORER_UPDATE_ "$f"; then
    die "$f was built with the test-update-url feature"
  fi
done

case "${RUST_SWITCH:-false}" in
  false) ;;
  true)
    [[ "${PUBLISH_RUST:-}" == true ]] || die "RUST_SWITCH needs PUBLISH_RUST=true"
    for arch in amd64 arm64; do
      for f in "disk-explorer-linux-$arch" "disk-explorer-rust-linux-$arch" "disk-explorer-rust-linux-$arch-gnu"; do
        [[ -s "$f" && -s "$f.sha256" ]] || die "RUST_SWITCH: $f is missing"
      done
      # Installations older than the bridge get this Go binary first.
      grep -aq "$switch" "disk-explorer-linux-$arch" \
        || die "RUST_SWITCH: disk-explorer-linux-$arch cannot move to Rust (not a bridge)"
    done
    printf '%s\n' "$tag" > "$switch"
    sha256sum "$switch" > "$switch.sha256" ;;
  *) die "RUST_SWITCH must be true or false" ;;
esac

cat ./*.sha256 > SHA256SUMS
rm ./*.sha256
sha256sum -c --quiet SHA256SUMS
