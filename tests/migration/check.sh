#!/bin/sh
# One migration scenario: sh <dir>/check.sh <scenario> gnu|musl
#
# <dir> is prepared by migration_linux_test.go: the real binaries, with their
# production URLs, in local releases. HTTPS_PROXY leads them to a local server
# that plays GitHub; its certificate is trusted by these processes only.
# gnu|musl is the Rust build this system must get. Needs no network, no root
# and nothing but a POSIX shell, so it also runs in base images.
set -eu

scenario=$1 want=$2
m=$(cd "$(dirname "$0")" && pwd)
case "$(uname -m)" in
  x86_64) arch=amd64 ;;
  aarch64) arch=arm64 ;;
esac
go_asset=disk-explorer-linux-$arch
musl_asset=disk-explorer-rust-linux-$arch
gnu_asset=$musl_asset-gnu
case "$want" in gnu) rust_asset=$gnu_asset ;; *) rust_asset=$musl_asset ;; esac

t=$(mktemp -d)
trap 'kill $! 2>/dev/null || true; rm -rf "$t"' EXIT
www=$t/www log=$t/requests data=$t/data
export HOME="$t/home" PATH="$t/bin:$PATH"
unset XDG_STATE_HOME XDG_CACHE_HOME DISK_EXPLORER_STATE_DIR DISK_EXPLORER_NO_UPDATE DISK_EXPLORER_NO_SNAPSHOT \
  DISK_EXPLORER_BIN DISK_EXPLORER_INSTALL_DIR NO_PROXY no_proxy || true
exe=$HOME/.local/bin/disk-explorer
mkdir -p "$www" "$t/bin" "$data/logs" "${exe%/*}"
cp "$m/helper" "$t/bin/curl"
: > "$log"

fail() { echo "FAIL [$scenario]: $*" >&2; exit 1; }
same() { cmp -s "$1" "$2" || fail "$1 is not $2"; }
says() { # says TEXT COMMAND...: the command succeeds and prints TEXT
  text=$1; shift
  "$@" > "$t/out" 2>&1 || { rc=$?; cat "$t/out" >&2; fail "exit $rc: $*"; }
  grep -qF -- "$text" "$t/out" || { cat "$t/out" >&2; fail "no \"$text\" from: $*"; }
}
refuses() { # refuses TEXT COMMAND...: the command fails and prints TEXT
  text=$1; shift
  if "$@" > "$t/out" 2>&1; then cat "$t/out" >&2; fail "should have failed: $*"; fi
  grep -qF -- "$text" "$t/out" || { cat "$t/out" >&2; fail "no \"$text\" from: $*"; }
}
only() { # only NAME...: nothing else next to the executable
  printf '%s\n' "$@" | sort > "$t/expected"
  ls -A "${exe%/*}" | sort > "$t/found"
  cmp -s "$t/expected" "$t/found" || fail "next to the executable: $(tr '\n' ' ' < "$t/found")"
}
asked() { grep -q "/$1\$" "$log"; }
install() { cp "$1" "$exe.new"; chmod 755 "$exe.new"; mv "$exe.new" "$exe"; }
publish() { # publish TAG: the latest release, as made by release-sums.sh
  rm -rf "${www:?}/$1"; ln -s "$m/rel/$1" "$www/$1"; echo "$1" > "$www/latest"
}
alter() { # alter TAG: same release, as files that the scenario can change
  rm -rf "${www:?}/$1"; mkdir "$www/$1"
  for f in "$m/rel/$1"/*; do ln -s "$f" "$www/$1/"; done
  echo "$1" > "$www/latest"
}
replace() { # replace TAG ASSET: contents from stdin, checksum updated
  rm "$www/$1/$2"; cat > "$www/$1/$2"
  sum=$(sha256sum "$www/$1/$2" | cut -d' ' -f1)
  sed "s/^[0-9a-f]*  $2\$/$sum  $2/" "$www/$1/SHA256SUMS" > "$t/sums"
  rm "$www/$1/SHA256SUMS"; mv "$t/sums" "$www/$1/SHA256SUMS"
}
state() { (cd "$HOME/.local/state" && find . -type f -exec sha256sum {} + | sort); }
grow() { head -c "$2" /dev/zero >> "$data/$1"; }
growth() { # history as seen by the installed binary, which works on a copy
  rm -rf "$t/copy"; cp -r "$HOME/.local/state/disk-explorer" "$t/copy"
  DISK_EXPLORER_STATE_DIR=$t/copy "$exe" --json "$data" | sed -n '/"growth_since"/,/\]/p'
}
known() { # every name was found in the history
  grep -q '"delta_bytes"' "$1" || { cat "$1" >&2; fail "$1: no history"; }
  if grep -q '"new": *true' "$1"; then cat "$1" >&2; fail "$1: names lost"; fi
}

"$m/helper" serve "$m/certs" "$www" "$log" "$t/addr" &
tries=0
until [ -s "$t/addr" ]; do
  tries=$((tries + 1)); [ "$tries" -lt 50 ] || fail "no local GitHub"
  sleep 0.1
done
HTTPS_PROXY=http://$(cat "$t/addr") https_proxy=$HTTPS_PROXY SSL_CERT_FILE=$m/certs/ca.pem
export HTTPS_PROXY https_proxy SSL_CERT_FILE
publish v3.0.0

# Names that Go or Rust escape, and one that is not UTF-8.
nfd=$(printf 'logs/nfd-e\314\201') nbsp=$(printf 'logs/nbsp\302\240x') latin=$(printf 'logs/latin-\351')
for f in "$nfd" "$nbsp" "$latin" logs/plain; do grow "$f" 2097152; done

case "$scenario" in
  full) # main -> bridge -> Rust -> newer Rust -> Go -> newer Go -> Rust
    install "$m/old"
    says "RAPPORT" "$exe" --summary "$data"
    grow "$nfd" 1048576; grow "$nbsp" 2097152; grow "$latin" 3145728
    state > "$t/state.go"
    [ -s "$t/state.go" ] || fail "Go saved no snapshot"

    says "Mise à jour installée" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    only disk-explorer
    growth > "$t/growth.go"
    known "$t/growth.go"

    says "--rollback" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$rust_asset"
    same "$exe.go-backup" "$m/rel/v3.0.0/$go_asset"
    only disk-explorer disk-explorer.go-backup
    says "disk-explorer v3.0.0" "$exe" -version
    state > "$t/state"; same "$t/state" "$t/state.go"

    # Rust reads the history of Go.
    growth > "$t/growth.rust"
    same "$t/growth.rust" "$t/growth.go"
    sleep 1
    says "CROISSANCE" "$exe" --summary "$data"
    state > "$t/state.rust"
    while read -r line; do grep -qF "$line" "$t/state.rust" || fail "lost snapshot $line"; done < "$t/state.go"
    [ "$(wc -l < "$t/state.rust")" -gt "$(wc -l < "$t/state.go")" ] || fail "Rust saved no snapshot"
    grow "$nfd" 3145728; grow "$nbsp" 2097152; grow "$latin" 1048576
    growth > "$t/growth.rust"
    known "$t/growth.rust"

    says "Déjà à jour" "$exe" --update
    publish v3.0.1
    says "Mise à jour installée" "$exe" --update
    same "$exe" "$m/rel/v3.0.1/$rust_asset"
    same "$exe.go-backup" "$m/rel/v3.0.0/$go_asset"

    : > "$log"
    says "v3.0.0 (version Go) restauré" "$exe" --rollback
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    only disk-explorer disk-explorer.go-hold
    [ ! -s "$log" ] || fail "--rollback used the network"
    state > "$t/state"; same "$t/state" "$t/state.rust"
    # Go reads the history of Rust.
    growth > "$t/growth.go"
    same "$t/growth.go" "$t/growth.rust"

    # Updates stay on Go until the user says otherwise.
    says "disk-explorer.go-hold" "$exe" --update
    same "$exe" "$m/rel/v3.0.1/$go_asset"
    says "Déjà à jour" "$exe" --update
    same "$exe" "$m/rel/v3.0.1/$go_asset"
    if asked "$musl_asset" || asked "$gnu_asset"; then fail "Rust came back after the rollback"; fi
    rm "$exe.go-hold"
    says "version Rust" "$exe" --update
    same "$exe" "$m/rel/v3.0.1/$rust_asset"
    # Documented way back when Rust does not start at all.
    mv "$exe.go-backup" "$exe"
    says "disk-explorer v3.0.1" "$exe" -version
    state > "$t/state"; same "$t/state" "$t/state.rust"
    ;;

  direct) # installations that did get a bridge release
    publish v2.4.0
    install "$m/old"
    says "Mise à jour installée" "$exe" --update
    same "$exe" "$m/rel/v2.4.0/$go_asset"
    says "Déjà à jour" "$exe" --update
    # Rust published without the switch: Go goes on.
    alter v3.0.0
    sed '/disk-explorer-rust-switch/d' "$m/rel/v3.0.0/SHA256SUMS" > "$t/sums"
    rm "$www/v3.0.0/SHA256SUMS"; mv "$t/sums" "$www/v3.0.0/SHA256SUMS"
    says "Mise à jour installée" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    only disk-explorer
    install "$m/rel/v2.4.0/$go_asset"
    publish v3.0.0
    says "version Rust" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$rust_asset"
    same "$exe.go-backup" "$m/rel/v2.4.0/$go_asset"
    ;;

  broken)
    bridge=$m/rel/v3.0.0/$go_asset
    alter v3.0.0
    printf '#!/bin/sh\nexit 127\n' | replace v3.0.0 "$gnu_asset"
    install "$bridge"
    says "version Rust" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$musl_asset"
    says "disk-explorer v3.0.0" "$exe" -version
    rm "$exe.go-backup"

    # No Rust binary starts: the running Go stays, or is updated as Go.
    printf '#!/no/such/loader\n' | replace v3.0.0 "$musl_asset"
    install "$bridge"
    says "version Go conservée" "$exe" --update
    same "$exe" "$bridge"
    only disk-explorer
    install "$m/rel/v2.4.0/$go_asset"
    says "version Go conservée" "$exe" --update
    same "$exe" "$bridge"
    only disk-explorer

    # A bad checksum stops everything: no other libc, no Go binary.
    for from in "$bridge" "$m/rel/v2.4.0/$go_asset"; do
      alter v3.0.0
      rm "$www/v3.0.0/$rust_asset"; echo tampered > "$www/v3.0.0/$rust_asset"
      install "$from"
      : > "$log"
      refuses "checksum" "$exe" --update
      same "$exe" "$from"
      only disk-explorer
      if asked "$go_asset" || { [ "$want" = gnu ] && asked "$musl_asset"; }; then fail "tried another binary"; fi
    done
    ;;

  tui)
    tui() { "$m/helper" tui "$t/screen" "$@" || { tail -c 3000 "$t/screen"; fail "TUI"; }; }
    install "$m/old"
    # The old TUI installs the bridge, which announces Rust without fetching it.
    tui "[u] installer" u "Version Rust de v3.0.0 disponible" q -- "$exe" "$data"
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    if asked "$rust_asset"; then fail "Rust downloaded without being asked"; fi

    : > "$log"
    DISK_EXPLORER_NO_UPDATE=1 tui "" q -- "$exe" "$data"
    [ ! -s "$log" ] || fail "network used despite DISK_EXPLORER_NO_UPDATE"

    install "$m/rel/v2.4.0/$go_asset"
    tui "version Rust, Go sauvegardé" u "DFWHY" "" "" q -- "$exe" "$data"
    grep -qF -- "--rollback" "$t/screen" || fail "the way back is not announced"
    same "$exe" "$m/rel/v3.0.0/$rust_asset"
    same "$exe.go-backup" "$m/rel/v2.4.0/$go_asset"
    only disk-explorer disk-explorer.go-backup

    says "restauré" "$exe" --rollback
    install "$m/rel/v3.0.0/$go_asset"
    : > "$log"
    tui "" q -- "$exe" "$data"
    asked latest || fail "the update check did not run"
    if grep -q "Version Rust" "$t/screen" || asked SHA256SUMS; then fail "Rust offered after a rollback"; fi
    ;;

  scripts) # install.sh and disk-explorer.sh (need bash)
    exe=$HOME/.local/bin/dfwhy
    says "Installé" bash "$m/install.sh"
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    says "dfwhy v3.0.0" "$exe" -version
    says "version Rust" "$exe" --update
    says "dfwhy v3.0.0" "$exe" -version
    says "dfwhy v3.0.0" "$exe" --rollback
    rm "$exe.go-hold"
    says "version Rust" "$exe" --update
    same "$exe" "$m/rel/v3.0.0/$rust_asset"
    says "Installé" bash "$m/install.sh"
    same "$exe" "$m/rel/v3.0.0/$go_asset"
    says "version Rust" "$exe" --update

    sed 's/^BINARY_TAG=.*/BINARY_TAG="v3.0.0"/' "$m/disk-explorer.sh" > "$t/disk-explorer.sh"
    cached=$HOME/.cache/disk-explorer/bin/v3.0.0/disk-explorer
    says "disk-explorer v3.0.0" bash "$t/disk-explorer.sh" --version
    same "$cached" "$m/rel/v3.0.0/$go_asset"
    says "version Rust" "$cached" --update
    same "$cached" "$m/rel/v3.0.0/$rust_asset"
    says "RAPPORT" bash "$t/disk-explorer.sh" --summary --top-count 5 --no-color --path "$data"
    says "disk-explorer v3.0.0" bash "$t/disk-explorer.sh" --version
    ;;

  *) fail "unknown scenario" ;;
esac
if grep REFUSED "$log"; then fail "unexpected host"; fi
echo "OK [$scenario] $want"
