#!/usr/bin/env bash
# Local verification. Steps (default: tests release migration):
#   tests      unit tests: Go, Bash, Rust with and without test-update-url
#   release    the four release binaries with their libc check, then a real
#              update on this machine
#   migration  from the published Go version to Rust and back, on this machine
#              (other systems: scripts/test-migration.sh)
#   bench      output parity with Go, then speed and memory (scripts/bench-rust.py)
set -euo pipefail
cd "$(dirname "$0")/.."

tests() {
  local pid failed=0 pids=() logs=rust/target/test-logs
  mkdir -p "$logs"
  { go vet ./... && go test ./...; } > "$logs/go.log" 2>&1 & pids+=($!)
  bash tests/run_tests.sh > "$logs/bash.log" 2>&1 & pids+=($!)
  {
    cargo test --manifest-path rust/Cargo.toml --locked &&
      cargo test --manifest-path rust/Cargo.toml --locked --features test-update-url
  } > "$logs/rust.log" 2>&1 & pids+=($!)
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  if [[ $failed == 1 ]]; then cat "$logs"/*.log; return 1; fi
  grep -hE '^(ok|Summary|test result)' "$logs"/*.log
}

migration() { go test -count=1 -v -tags migration ./tests/migration; }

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

[[ $# -gt 0 ]] || set -- tests release migration
for step in "$@"; do
  case "$step" in
    tests|release|migration|bench) "$step" ;;
    *) echo "usage: $0 [tests] [release] [migration] [bench]" >&2; exit 64 ;;
  esac
done
