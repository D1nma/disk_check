#!/usr/bin/env bash
# The migration test on real systems: Rust glibc on Debian, musl on Alpine,
# with the binaries built as in release.yml. Each scenario of
# tests/migration/check.sh runs in its own sandbox without network (docker,
# else bwrap). On this machine alone, without images:
#   go test -count=1 -tags migration ./tests/migration
set -euo pipefail
cd "$(dirname "$0")/.."
work=$PWD/rust/target/migration
debian=debian:12-slim
alpine=alpine:3.20

go test -count=1 -tags migration ./tests/migration -args -release-build -build-only
mkdir -p "$work"/{images,logs}
rm -f "$work"/logs/*

rootfs() { # rootfs IMAGE: unpacked once
  local dir=$work/images/${1/:/-}
  if [[ ! -d "$dir" ]]; then
    rm -rf "$dir.tmp"
    python3 -I scripts/fetch-image.py "$1" "$dir.tmp"
    mkdir "$dir.tmp/m"
    mv "$dir.tmp" "$dir"
  fi
}
sandbox() { # sandbox IMAGE COMMAND...: nothing of this machine but /m
  local image=$1; shift
  if command -v docker > /dev/null; then
    docker run --rm --network none -v "$work/m:/m:ro" "$image" "$@"
  else
    bwrap --unshare-all --die-with-parent --clearenv --setenv PATH /usr/sbin:/usr/bin:/sbin:/bin \
      --ro-bind "$work/images/${image/:/-}" / --proc /proc --dev /dev --tmpfs /tmp --chdir /tmp \
      --ro-bind "$work/m" /m "$@"
  fi
}

if ! command -v docker > /dev/null; then
  rootfs "$debian"
  rootfs "$alpine"
fi
pids=() failed=0
# Alpine has no bash, which install.sh and disk-explorer.sh need.
for run in "$debian gnu "{full,direct,broken,tui,scripts} "$alpine musl "{full,direct,broken,tui}; do
  read -r image want scenario <<< "$run"
  sandbox "$image" sh /m/check.sh "$scenario" "$want" > "$work/logs/${image/:/-}-$scenario.log" 2>&1 &
  pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
tail -n 15 "$work"/logs/*.log
exit "$failed"
