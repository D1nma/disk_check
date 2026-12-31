#!/usr/bin/env bash
# Local verification of the Rust build. Steps (default: tests release):
#   tests    unit tests, with and without the test-update-url feature
#   release  the four release binaries with their libc check, then a real
#            update on this machine
#   bench    output parity with Go, then speed and memory (scripts/bench-rust.py)
set -euo pipefail
cd "$(dirname "$0")/.."

tests() {
  cargo test --manifest-path rust/Cargo.toml --locked
  cargo test --manifest-path rust/Cargo.toml --locked --features test-update-url
}

release() {
  export DISK_EXPLORER_VERSION="${DISK_EXPLORER_VERSION:-v0.0.0-local}"
  local target pid failed=0 pids=() logs=rust/target/release-logs
  mkdir -p "$logs"
  for target in {x86_64,aarch64}-unknown-linux-{gnu,musl}; do
    bash scripts/build-rust-release.sh "$target" > "$logs/$target.log" 2>&1 &
    pids+=($!)
  done
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  if [[ $failed == 1 ]]; then cat "$logs"/*.log; return 1; fi
  tail -qn 1 "$logs"/*.log

  local work=rust/target/update-test want=musl libc min
  bash scripts/test-rust-update.sh prepare "$work"
  # This machine must get glibc when it has one that is recent enough.
  libc="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
  min="$(sed -n 's/^pub const MIN_GLIBC: (u32, u32) = (\([0-9]*\), \([0-9]*\));$/\1.\2/p' rust/src/updater.rs)"
  if [[ "$libc" == glibc\ * && "$(printf '%s\n' "$min" "${libc#glibc }" | sort -V | head -n 1)" == "$min" ]]; then
    want=gnu
  fi
  sh "$work/check.sh" check "$PWD/$work" "$want"
}

bench() { python3 scripts/bench-rust.py; }

[[ $# -gt 0 ]] || set -- tests release
for step in "$@"; do
  case "$step" in
    tests|release|bench) "$step" ;;    *) echo "usage: $0 [tests] [release] [bench]" >&2; exit 64 ;;
  esac
done
