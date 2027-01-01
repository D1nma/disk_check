//go:build migration

// Package migration checks the move from the published Go version to Rust with
// real binaries: Go built from main, the bridge, Rust glibc and musl, and the
// way back. The scenarios are in check.sh.
//
//	go test -count=1 -tags migration ./tests/migration
//	go test -count=1 -tags migration ./tests/migration -args -bridge bf88199
//
// It needs cargo with the musl target and the history of main. Everything is
// written under rust/target/migration.
package migration

import (
	"flag"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
)

// oldRef is main when the Rust rewrite started: the same Go code as v2.3.0.
const oldRef = "cfb6ada"

var (
	bridgeRef = flag.String("bridge", "", "build the bridge from this commit instead of the working tree")
	rustRef   = flag.String("rust", "", "same for the Rust build")
	release   = flag.Bool("release-build", false, "build Rust with scripts/build-rust-release.sh, as published")
	prebuilt  = flag.Bool("prebuilt", false, "keep the binaries of the last run: only check.sh and the helper are refreshed")
	buildOnly = flag.Bool("build-only", false, "prepare the files for scripts/test-migration.sh, run nothing")
)

type builder struct {
	t    *testing.T
	root string // repository
	m    string // what check.sh needs
}

// run executes a command in dir; the test fails with its output.
func (b *builder) run(dir string, env []string, name string, args ...string) {
	cmd := exec.Command(name, args...)
	cmd.Dir, cmd.Env = dir, append(os.Environ(), env...)
	if out, err := cmd.CombinedOutput(); err != nil {
		b.t.Errorf("%s %s: %v\n%s", name, strings.Join(args, " "), err, out)
	}
}

// source returns the files of a commit.
func (b *builder) source(ref string) string {
	dir := b.t.TempDir()
	tar := filepath.Join(dir, "src.tar")
	b.run(b.root, nil, "git", "archive", "-o", tar, ref)
	b.run(dir, nil, "tar", "-xf", tar)
	return dir
}

func (b *builder) goBuild(src, version, out string) {
	b.run(src, []string{"CGO_ENABLED=0"}, "go", "build",
		"-ldflags", "-s -w -X main.version="+version, "-o", out, "./cmd/disk-explorer")
}

func (b *builder) rustBuild(src, libc, version, out string) {
	machine := map[string]string{"amd64": "x86_64", "arm64": "aarch64"}[runtime.GOARCH]
	target := machine + "-unknown-linux-" + libc
	env := []string{"DISK_EXPLORER_VERSION=" + version}
	if *release {
		b.run(src, env, "bash", "scripts/build-rust-release.sh", target, out)
		return
	}
	// Same code, built faster and linked against the glibc of this machine. Own
	// directory: never overwrite the release binaries.
	dir := filepath.Join(b.root, "rust/target/migration/build")
	env = append(env, "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld",
		"CARGO_PROFILE_RELEASE_LTO=off", "CARGO_PROFILE_RELEASE_OPT_LEVEL=1", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16")
	b.run(src, env, "cargo", "build", "--quiet", "--manifest-path", "rust/Cargo.toml", "--locked", "--release",
		"--target", target, "--target-dir", dir)
	b.run(b.root, nil, "cp", filepath.Join(dir, target, "release/disk-explorer"), out)
}

func (b *builder) build() {
	t, arch := b.t, runtime.GOARCH
	if err := os.RemoveAll(b.m); err != nil {
		t.Fatal(err)
	}
	tags := []string{"v2.4.0", "v3.0.0", "v3.0.1"}
	for _, d := range append([]string{"../certs"}, tags...) {
		if err := os.MkdirAll(filepath.Join(b.m, "rel", d), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	old, bridge, rust := b.source(oldRef), b.root, b.root
	if *bridgeRef != "" {
		bridge = b.source(*bridgeRef)
	}
	if *rustRef != "" {
		rust = b.source(*rustRef)
	}
	rel := func(tag, asset string) string { return filepath.Join(b.m, "rel", tag, asset+arch) }

	var wg sync.WaitGroup
	wg.Go(func() {
		b.goBuild(old, "v2.3.0", filepath.Join(b.m, "old"))
		for _, tag := range tags {
			b.goBuild(bridge, tag, rel(tag, "disk-explorer-linux-"))
		}
	})
	for libc, suffix := range map[string]string{"gnu": "-gnu", "musl": ""} {
		wg.Go(func() {
			for _, tag := range tags[1:] {
				b.rustBuild(rust, libc, tag, rel(tag, "disk-explorer-rust-linux-")+suffix)
			}
		})
	}
	wg.Wait()
	if t.Failed() {
		t.FailNow()
	}

	// Releases finished by the same script as the real ones. The binaries of
	// the other architecture only have to be there.
	other := map[string]string{"amd64": "arm64", "arm64": "amd64"}[arch]
	for _, tag := range tags {
		dir := filepath.Join(b.m, "rel", tag)
		files, _ := filepath.Glob(filepath.Join(dir, "*"))
		for _, f := range files {
			name := filepath.Base(f)
			twin := strings.Replace(name, arch, other, 1)
			b.run(dir, nil, "cp", name, twin)
			b.run(dir, nil, "sh", "-c", `for f; do sha256sum "$f" > "$f.sha256"; done`, "sh", name, twin)
		}
		rust, move := "PUBLISH_RUST=true", "RUST_SWITCH=true"
		if tag == "v2.4.0" {
			rust, move = "PUBLISH_RUST=", "RUST_SWITCH="
		} else if *bridgeRef != "" {
			// The script refuses a Go build that is no bridge: switch by hand.
			b.run(b.root, []string{rust}, "bash", "scripts/release-sums.sh", dir, tag)
			b.run(dir, nil, "sh", "-c", "f=disk-explorer-rust-switch; echo > $f; sha256sum $f >> SHA256SUMS")
			continue
		}
		b.run(b.root, []string{rust, move}, "bash", "scripts/release-sums.sh", dir, tag)
	}
}

func (b *builder) scripts() {
	helper := filepath.Join(b.m, "helper")
	b.run(b.root, []string{"CGO_ENABLED=0"}, "go", "build", "-o", helper, "./tests/migration/helper")
	b.run(b.root, nil, helper, "gen", filepath.Join(b.m, "certs"))
	for _, f := range []string{"tests/migration/check.sh", "install.sh", "disk-explorer.sh"} {
		b.run(b.root, nil, "cp", f, b.m)
	}
	if b.t.Failed() {
		b.t.FailNow()
	}
}

func TestMigration(t *testing.T) {
	root, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}
	b := &builder{t: t, root: root, m: filepath.Join(root, "rust/target/migration/m")}
	if !*prebuilt {
		b.build()
	}
	b.scripts()
	if *buildOnly {
		return
	}
	// This machine must get glibc when it has one that is recent enough.
	want := "musl"
	if out, _ := exec.Command("getconf", "GNU_LIBC_VERSION").Output(); strings.HasPrefix(string(out), "glibc 2.") {
		if minor := strings.TrimPrefix(strings.TrimSpace(string(out)), "glibc 2."); minor >= "31" {
			want = "gnu"
		}
	}
	for _, scenario := range []string{"full", "direct", "broken", "tui", "scripts"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()
			out, err := exec.Command("sh", filepath.Join(b.m, "check.sh"), scenario, want).CombinedOutput()
			if err != nil {
				t.Fatalf("%v\n%s", err, out)
			}
			t.Logf("%s", out)
		})
	}
}
