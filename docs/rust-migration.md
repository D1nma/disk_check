# Moving Go installations to Rust

The tool is now called `dfwhy`. Installations made before keep the command
`disk-explorer`, used below; for a new one, read `dfwhy` in the commands and in
the names of the files next to the executable. Release files keep the old name.

Starting with v2.5.0, updating moves existing Go installations to Rust. v2.4.0 is already a bridge. Linux amd64 and arm64 only. Every other platform, and the binaries sent to
remote hosts by the Go version, stay on Go.

## What users see

Installations only look at the latest release, so a user may skip any version.
A switch release therefore carries two things for each architecture: the Go
"bridge" under the old name (`disk-explorer-linux-<arch>`) and the Rust
binaries (`disk-explorer-rust-linux-<arch>[-gnu]`).

| Installed | `--update`, or `[u]` in the TUI |
|-----------|----------|
| Go ≤ v2.3.0 | installs the bridge; **a second `--update` installs Rust**. The TUI announces it with the command to run, and downloads nothing by itself. |
| an earlier bridge | installs Rust directly |
| `install.sh`, `disk-explorer.sh` | unchanged: they install the bridge, then as above. For `disk-explorer.sh`, the command in the TUI banner names the cached binary. |

The bridge picks glibc when the system has glibc ≥ 2.31, else musl (same rule
as `rust/src/updater.rs`), checks the SHA256, then runs `-version` (5 s at most,
exact version). glibc does not start: musl. musl does not start either: Go
stays. A download or checksum error stops the update.

`DISK_EXPLORER_NO_UPDATE` still disables the background check. The Rust updater
needs `curl`; the bridge warns when it is missing.

## Files

Next to the executable:

- `disk-explorer.go-backup`: the Go binary that Rust replaced. Rust updates keep it.
- `disk-explorer.go-hold`: written by a rollback. While it exists, updates stay on Go.

There is no configuration file. The scan history
(`~/.local/state/disk-explorer`) is shared: each version reads what the other wrote.

## Going back to Go

```bash
disk-explorer --rollback
```

If Rust does not start at all:

```bash
cd "$(dirname "$(readlink -f "$(command -v disk-explorer)")")"
touch disk-explorer.go-hold
mv disk-explorer.go-backup disk-explorer
```

To try Rust again: remove `disk-explorer.go-hold`, then `disk-explorer --update`.

## Publishing

Two repository variables (Settings → Secrets and variables → Actions). Both are
off when unset and are enabled for v2.5.0 and later releases:

| `PUBLISH_RUST` | `RUST_SWITCH` | Release |
|---|---|---|
| – | – | Go only |
| `true` | – | Rust binaries are published, nobody is moved |
| `true` | `true` | adds `disk-explorer-rust-switch`, which the bridge looks for in `SHA256SUMS` |
| – | `true` | fails before publishing |

`scripts/release-sums.sh` also refuses a switch release with a missing binary,
with a Go binary that is not a bridge, or a Rust binary built with `test-update-url`.

1. Run `bash scripts/test-migration.sh` (Debian and Alpine, docker or bwrap).
2. Optional: publish a normal release first. Its Go binary is already a bridge.
3. Set both variables to `true`, then push the tag.
4. Keep both on for the following releases: an old Go installation may show up
   at any time, and needs the bridge and Rust in the latest release.

To stop moving users, delete `RUST_SWITCH` and publish a new version.
Installations already on Rust stay there as long as releases contain Rust binaries.
