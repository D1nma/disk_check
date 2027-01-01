#!/usr/bin/env bash
# Build one Rust release binary and check what it needs at run time.
#
#   DISK_EXPLORER_VERSION=v1.2.3 scripts/build-rust-release.sh <target> [output]
#
# Targets: {x86_64,aarch64}-unknown-linux-{gnu,musl}.
# musl binaries must be static. gnu binaries are linked against the glibc of
# Debian 11 (pinned packages, used as a link-time sysroot only), whatever the
# glibc of the build machine, and must not need more than updater::MIN_GLIBC.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
target="${1:?usage: $0 <target> [output]}"
output="${2:-}"
snapshot="https://snapshot.debian.org/archive/debian/20240701T000000Z/pool/main/g"

die() { printf 'build-rust-release: %s\n' "$*" >&2; exit 1; }

case "$target" in
  x86_64-unknown-linux-gnu)
    deb_arch=amd64 triple=x86_64-linux-gnu
    packages="glibc/libc6_2.31-13+deb11u10_amd64.deb 387b0ff08147f8bd9d83dfe9db0e4d39fef5f6d29700297acdd6a5711eb981a7
glibc/libc6-dev_2.31-13+deb11u10_amd64.deb a326ade1e1a2763012d8eb86f93702374ede357881e157edbd69be9a39a4af2e
gcc-10/libgcc-s1_10.2.1-6_amd64.deb e478f2709d8474165bb664de42e16950c391f30eaa55bc9b3573281d83a29daf" ;;
  aarch64-unknown-linux-gnu)
    deb_arch=arm64 triple=aarch64-linux-gnu
    packages="glibc/libc6_2.31-13+deb11u10_arm64.deb fc98fcad48de0694e451c2749603a08cf56247ef67f1e0921f63ca81b6319692
glibc/libc6-dev_2.31-13+deb11u10_arm64.deb 31f5206f1f5dac390e0ee89faa0a189c8389aeaadf50249b5006c08c87c41eb2
gcc-10/libgcc-s1_10.2.1-6_arm64.deb e2fcdb378d3c1ad1bcb64d4fb6b37aab44011152beca12a4944f435a2582df1f" ;;
  x86_64-unknown-linux-musl) ;;
  aarch64-unknown-linux-musl)
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld ;;
  *) die "unsupported target: $target" ;;
esac

# Download, verify and unpack the pinned packages into $1.
make_sysroot() {
  local dest=$1 tmp file sum link
  tmp="$dest.tmp"
  rm -rf "$tmp"
  mkdir -p "$tmp/debs" "$tmp/root"
  while read -r file sum; do
    curl -fsSL --retry 5 --max-time 120 -o "$tmp/debs/${file##*/}" "$snapshot/$file"
    echo "$sum  $tmp/debs/${file##*/}" | sha256sum -c --quiet - || die "bad checksum: $file"
    dpkg-deb -x "$tmp/debs/${file##*/}" "$tmp/root"
  done <<< "$packages"
  # The loader, libdl.so & co are absolute links: keep them inside the sysroot,
  # or the linker would silently pick the build machine's libraries.
  while IFS= read -r link; do
    ln -sfn "$dest$(readlink "$link")" "$link"
  done < <(find "$tmp/root" -type l -lname '/*')
  mv "$tmp/root" "$dest"
  rm -rf "$tmp"
}

if [[ "$target" == *-gnu ]]; then
  sysroot="$root/rust/target/sysroots/debian11-$deb_arch"
  [[ -d "$sysroot" ]] || make_sysroot "$sysroot"
  upper="$(tr 'a-z-' 'A-Z_' <<< "$target")"
  export "CARGO_TARGET_${upper}_LINKER=$triple-gcc"
  # -B and -L come before the compiler's own directories (crt1.o, libc.so).
  flags=(
    -C "link-arg=--sysroot=$sysroot"
    -C "link-arg=-B$sysroot/usr/lib/$triple"
    -C "link-arg=-L$sysroot/usr/lib/$triple"
    -C "link-arg=-L$sysroot/lib/$triple"
  )
  CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; printf '%s' "${flags[*]}")"
  export CARGO_ENCODED_RUSTFLAGS
fi

cargo build --manifest-path "$root/rust/Cargo.toml" --locked --release --target "$target"
bin="$root/rust/target/$target/release/disk-explorer"

export LC_ALL=C
needed="$(readelf -dW "$bin" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | tr '\n' ' ')"
interp="$(readelf -lW "$bin" | sed -n 's/.*program interpreter: \(.*\)\]/\1/p')"
versions="$(readelf -VW "$bin" | grep -o 'GLIBC_[A-Za-z0-9_.]*' | sort -Vu || true)"

if [[ "$target" == *-musl ]]; then
  [[ -z "$needed$interp$versions" ]] || die "$target is not static: $needed$interp"
  echo "$target: static"
else
  min="$(sed -n 's/^pub const MIN_GLIBC: (u32, u32) = (\([0-9]*\), \([0-9]*\));$/\1.\2/p' "$root/rust/src/updater.rs")"
  [[ -n "$min" ]] || die "MIN_GLIBC not found in updater.rs"
  # GLIBC_PRIVATE or GLIBC_ABI_* tie the binary to a glibc we did not choose.
  if grep -q '^GLIBC_[^0-9]' <<< "$versions"; then die "$target: unexpected version: $versions"; fi
  max="$(tail -n 1 <<< "$versions")"; max="${max#GLIBC_}"
  [[ -n "$max" ]] || die "$target: no GLIBC version found"
  [[ "$(printf '%s\n' "$max" "$min" | sort -V | tail -n 1)" == "$min" ]] \
    || die "$target needs glibc $max, documented minimum is $min"
  for lib in $needed; do
    case "$lib" in
      libc.so.6|libm.so.6|libdl.so.2|libpthread.so.0|librt.so.1|libutil.so.1|libgcc_s.so.1|ld-linux-*) ;;
      *) die "$target: unexpected dependency $lib" ;;
    esac
  done
  echo "$target: needs glibc >= $max (documented minimum: $min), $interp, $needed"
fi

if [[ -n "$output" ]]; then cp "$bin" "$output"; fi
