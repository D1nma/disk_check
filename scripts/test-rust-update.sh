#!/bin/sh
# End-to-end check of the Rust updater: an old musl binary updates itself from
# a local fake release and must install the variant that suits the system.
#
#   scripts/test-rust-update.sh prepare <dir>      build the old binary, lay out the release
#   sh <dir>/check.sh check <dir> gnu|musl         run on any system (no curl, no network)
#
# `prepare` needs both binaries of this machine's architecture, already built
# by build-rust-release.sh with the same DISK_EXPLORER_VERSION.
set -eu

case "$(uname -m)" in
  x86_64) arch=x86_64 goarch=amd64 ;;
  aarch64) arch=aarch64 goarch=arm64 ;;
  *) echo "unsupported machine" >&2; exit 1 ;;
esac
cmd=$1 dir=$2
asset=disk-explorer-rust-linux-$goarch

case "$cmd" in
  prepare)
    root=$(cd "$(dirname "$0")/.." && pwd)
    mkdir -p "$dir/bin"
    dir=$(cd "$dir" && pwd)
    built="$root/rust/target/$arch-unknown-linux"
    tag=$("$built-musl/release/disk-explorer" -version | sed 's/^disk-explorer //')
    rel="$dir/releases/download/$tag"
    mkdir -p "$rel"
    cp "$built-gnu/release/disk-explorer" "$rel/$asset-gnu"
    cp "$built-musl/release/disk-explorer" "$rel/$asset"
    (cd "$rel" && sha256sum "$asset-gnu" "$asset" > SHA256SUMS)
    echo "{\"tag_name\": \"$tag\"}" > "$dir/latest.json"
    # Own target directory: never overwrite the release binaries.
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld DISK_EXPLORER_VERSION=v0.0.0-0 \
      cargo build --manifest-path "$root/rust/Cargo.toml" --locked --release \
      --target "$arch-unknown-linux-musl" --features test-update-url --target-dir "$dir/build"
    cp "$dir/build/$arch-unknown-linux-musl/release/disk-explorer" "$dir/old"
    cp "$0" "$dir/check.sh"
    # Stand-in for curl, absent from most base images: file:// only.
    cat > "$dir/bin/curl" <<'EOF'
#!/bin/sh
out= prev= url=
for a in "$@"; do
  if [ "$prev" = -o ]; then out=$a; fi
  prev=$a url=$a
done
if [ -n "$out" ]; then cp "${url#file://}" "$out"; else cat "${url#file://}"; fi
EOF
    chmod 755 "$dir/bin/curl"
    ;;
  check)
    want=$3
    tag=$(sed 's/.*: "\(.*\)".*/\1/' "$dir/latest.json")
    rel="$dir/releases/download/$tag"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    cp "$dir/old" "$tmp/disk-explorer"
    PATH="$dir/bin:$PATH" DISK_EXPLORER_UPDATE_API="file://$dir/latest.json" DISK_EXPLORER_UPDATE_BASE="file://$dir" \
      "$tmp/disk-explorer" --update
    case "$want" in gnu) file="$rel/$asset-gnu" ;; *) file="$rel/$asset" ;; esac
    cmp "$tmp/disk-explorer" "$file" || { echo "FAIL: expected the $want binary" >&2; exit 1; }
    test "$("$tmp/disk-explorer" -version)" = "disk-explorer $tag"
    "$tmp/disk-explorer" --summary --no-snapshot "$dir/bin" > /dev/null
    test "$(ls -A "$tmp")" = disk-explorer
    echo "OK: $want installed"
    ;;
  *) echo "usage: $0 prepare <dir> | check <dir> gnu|musl" >&2; exit 64 ;;
esac
