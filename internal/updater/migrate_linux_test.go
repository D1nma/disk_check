package updater

import (
	"crypto/sha256"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

const testTag = "v9.9.9"

// release is a fake GitHub release; requests lists what was asked for.
type release struct {
	files    map[string]string
	badSum   string // asset whose checksum line is wrong
	requests []string
}

func (r *release) serve(t *testing.T) {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		name := filepath.Base(req.URL.Path)
		r.requests = append(r.requests, name)
		switch body, ok := r.files[name]; {
		case name == "latest":
			fmt.Fprintf(w, `{"tag_name": %q}`, testTag)
		case name == "SHA256SUMS":
			for n, body := range r.files {
				if n == r.badSum {
					body += "tampered"
				}
				fmt.Fprintf(w, "%x  %s\n", sha256.Sum256([]byte(body)), n)
			}
		case ok:
			fmt.Fprint(w, body)
		default:
			http.NotFound(w, req)
		}
	}))
	oldRepo, oldAPI := repoURL, apiURL
	repoURL, apiURL = srv.URL, srv.URL+"/latest"
	t.Cleanup(func() {
		srv.Close()
		repoURL, apiURL = oldRepo, oldAPI
	})
}

func (r *release) asked(name string) bool {
	for _, n := range r.requests {
		if n == name {
			return true
		}
	}
	return false
}

func skipUnlessRust(t *testing.T) {
	t.Helper()
	if !rustSupported(runtime.GOOS, runtime.GOARCH) {
		t.Skip("no Rust build for this platform")
	}
}

var (
	goName   = goAsset(runtime.GOOS, runtime.GOARCH)
	muslName = fmt.Sprintf("disk-explorer-rust-%s-%s", runtime.GOOS, runtime.GOARCH)
	gnuName  = muslName + "-gnu"
)

const (
	starts = "#!/bin/sh\necho disk-explorer " + testTag + "\n"
	broken = "#!/bin/sh\nexit 127\n"
)

func TestFetchRustFallbacks(t *testing.T) {
	old := startTimeout
	startTimeout = 500 * time.Millisecond
	defer func() { startTimeout = old }()
	musl := starts + "# musl\n"

	for _, tt := range []struct {
		name, gnu, musl, badSum string
		want                    string // installed contents, "" for an error
		noRust                  bool   // the error is errNoRustStarts
	}{
		{name: "glibc starts", gnu: starts, musl: musl, want: starts},
		{name: "glibc missing library", gnu: broken, musl: musl, want: musl},
		{name: "glibc no loader", gnu: "#!/no/such/loader\n", musl: musl, want: musl},
		{name: "glibc wrong version", gnu: "#!/bin/sh\necho disk-explorer v1.0.0\n", musl: musl, want: musl},
		{name: "glibc hangs", gnu: "#!/bin/sh\nexec sleep 60\n", musl: musl, want: musl},
		{name: "nothing starts", gnu: broken, musl: broken, noRust: true},
		{name: "glibc checksum", gnu: starts, musl: musl, badSum: gnuName},
		{name: "musl checksum", gnu: broken, musl: musl, badSum: muslName},
	} {
		t.Run(tt.name, func(t *testing.T) {
			r := &release{files: map[string]string{gnuName: tt.gnu, muslName: tt.musl}, badSum: tt.badSum}
			r.serve(t)
			sums, err := fetchSums(testTag)
			if err != nil {
				t.Fatal(err)
			}
			dest := filepath.Join(t.TempDir(), "new")
			err = fetchRust(testTag, []string{gnuName, muslName}, sums, dest)
			got, _ := os.ReadFile(dest)
			if string(got) != tt.want || (err == nil) != (tt.want != "") || (err == errNoRustStarts) != tt.noRust {
				t.Fatalf("got %q, err %v", got, err)
			}
			if tt.badSum == gnuName && r.asked(muslName) {
				t.Error("a bad checksum must stop the update, not try the next asset")
			}
		})
	}
}

// Prefetch picks the kind of binary; a bad Rust checksum never ends in Go.
func TestPrefetchSwitchRelease(t *testing.T) {
	skipUnlessRust(t)
	hold, _ := HoldFile()
	for _, tt := range []struct {
		name       string
		files      map[string]string
		badSum     string
		held       bool
		want       string
		rust, fail bool
	}{
		{name: "switch", files: map[string]string{SwitchAsset: "", muslName: starts, goName: "go"}, want: starts, rust: true},
		{name: "rust only published", files: map[string]string{muslName: starts, goName: "go"}, want: "go"},
		{name: "no rust", files: map[string]string{goName: "go"}, want: "go"},
		{name: "rust does not start", files: map[string]string{SwitchAsset: "", muslName: broken, goName: "go"}, want: "go", fail: true},
		{name: "bad rust checksum", files: map[string]string{SwitchAsset: "", muslName: starts, goName: "go"}, badSum: muslName},
		{name: "after a rollback", files: map[string]string{SwitchAsset: "", muslName: starts, goName: "go"}, held: true, want: "go"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			r := &release{files: tt.files, badSum: tt.badSum}
			r.serve(t)
			if tt.held {
				if err := os.WriteFile(hold, nil, 0o644); err != nil {
					t.Fatal(err)
				}
				defer os.Remove(hold)
			}
			p, err := Prefetch(testTag)
			defer os.Remove(p.File)
			got, _ := os.ReadFile(p.File)
			if string(got) != tt.want || (err == nil) != (tt.want != "") || p.Rust != tt.rust || p.RustFailed != tt.fail {
				t.Fatalf("got %q, %+v, err %v", got, p, err)
			}
			if tt.badSum != "" && r.asked(goName) {
				t.Error("a bad Rust checksum must not fall back to Go")
			}
			left, _ := filepath.Glob(filepath.Join(filepath.Dir(hold), "disk-explorer-*.tmp"))
			if len(left) > 0 && (err != nil || len(left) > 1) {
				t.Errorf("temp files left: %v", left)
			}
		})
	}
}

func TestUpdateAvailableSameVersion(t *testing.T) {
	skipUnlessRust(t)
	r := &release{files: map[string]string{SwitchAsset: "", muslName: starts, goName: "go"}}
	r.serve(t)
	if up, ok := UpdateAvailable(testTag); !ok || !up.Migration || up.Tag != testTag {
		t.Fatalf("running %s: %+v %v, want its Rust build", testTag, up, ok)
	}
	if r.asked(muslName) {
		t.Error("the background check must not download the Rust build")
	}
	if up, ok := UpdateAvailable("v9.0.0"); !ok || up.Migration {
		t.Fatalf("older version: %+v %v, want a normal update", up, ok)
	}
	if _, ok := UpdateAvailable("v10.0.0"); ok {
		t.Fatal("a newer version must not be offered anything")
	}

	hold, _ := HoldFile()
	if err := os.WriteFile(hold, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	defer os.Remove(hold)
	r.requests = nil
	if _, ok := UpdateAvailable(testTag); ok || r.asked("SHA256SUMS") {
		t.Fatalf("after a rollback nothing must be offered nor fetched: %v %v", ok, r.requests)
	}
}

func TestBackupKeepsTheRunningBinary(t *testing.T) {
	exe := filepath.Join(t.TempDir(), "disk-explorer")
	if err := backupRunning(exe); err != nil {
		t.Fatal(err)
	}
	self, _ := os.Executable()
	want, _ := os.ReadFile(self)
	got, err := os.ReadFile(exe + backupSuffix)
	if err != nil || string(got) != string(want) {
		t.Fatalf("backup differs from the running binary (%v)", err)
	}
	if fi, _ := os.Stat(exe + backupSuffix); fi.Mode().Perm() != 0o755 {
		t.Errorf("backup mode %v", fi.Mode())
	}
	if ents, _ := os.ReadDir(filepath.Dir(exe)); len(ents) != 1 {
		t.Errorf("files left: %v", ents)
	}
	if err := backupRunning(filepath.Join(t.TempDir(), "missing", "disk-explorer")); err == nil {
		t.Error("an impossible backup must be reported")
	}
}

// The bridge and the Rust build must agree on these values.
func TestSharedWithRust(t *testing.T) {
	src, err := os.ReadFile("../../rust/src/updater.rs")
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		fmt.Sprintf("pub const MIN_GLIBC: (u32, u32) = (%d, %d);", minGlibc[0], minGlibc[1]),
		fmt.Sprintf("pub const BACKUP_SUFFIX: &str = %q;", backupSuffix),
		fmt.Sprintf("pub const HOLD_SUFFIX: &str = %q;", holdSuffix),
	} {
		if !strings.Contains(string(src), want) {
			t.Errorf("rust/src/updater.rs does not have: %s", want)
		}
	}
}

// Same cases as glibc_detection_by_system and update_candidates_by_glibc in
// the Rust build: both updaters must pick the same binary.
func TestCandidatesBySystem(t *testing.T) {
	const amd64 = "disk-explorer-rust-linux-amd64"
	sums := strings.Join([]string{"x  " + SwitchAsset, "x  " + amd64, "x  " + amd64 + "-gnu",
		"x  disk-explorer-rust-linux-arm64", "x  disk-explorer-rust-linux-arm64-gnu"}, "\n")
	system := func(libc string) string {
		root := t.TempDir()
		dir := filepath.Join(root, "usr/lib")
		os.MkdirAll(dir, 0o755)
		os.Symlink("usr/lib", filepath.Join(root, "lib64"))
		os.Symlink("usr/lib", filepath.Join(root, "lib"))
		for _, ld := range []string{"ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1"} {
			os.WriteFile(filepath.Join(dir, ld), []byte("ld"), 0o755)
		}
		if libc != "" {
			os.WriteFile(filepath.Join(dir, "libc.so.6"), []byte(libc), 0o755)
		}
		return root
	}
	banner := func(v string) string {
		return "\x7fELF\x00GNU C Library (Debian GLIBC " + v + "-13) stable release version " + v + ".\nCopyright"
	}
	for _, tt := range []struct {
		name, root, arch string
		gnu              bool
	}{
		{"Debian 11", system(banner("2.31")), "amd64", true},
		{"Debian 11 arm64", system(banner("2.31")), "arm64", true},
		{"glibc 3.0", system(banner("3.0")), "amd64", true},
		{"development glibc", system("GNU C Library (GNU libc) development release version 2.43.9000.\n"), "amd64", true},
		{"Ubuntu 18.04", system(banner("2.27")), "amd64", false},
		{"gcompat without libc", system(""), "amd64", false},
		{"gcompat with musl", system("musl libc (x86_64)\nVersion 1.2.5\n"), "amd64", false},
		{"no loader", t.TempDir(), "amd64", false},
	} {
		want := []string{"disk-explorer-rust-linux-" + tt.arch}
		if tt.gnu {
			want = append([]string{want[0] + "-gnu"}, want...)
		}
		if got := rustCandidates(sums, "linux", tt.arch, tt.root); fmt.Sprint(got) != fmt.Sprint(want) {
			t.Errorf("%s: %v, want %v", tt.name, got, want)
		}
	}
	debian := system(banner("2.36"))
	for _, p := range [][2]string{{"linux", "riscv64"}, {"linux", "386"}, {"darwin", "arm64"}} {
		if got := rustCandidates(sums, p[0], p[1], debian); got != nil {
			t.Errorf("%v must stay on Go, got %v", p, got)
		}
	}
	if got := rustCandidates("x  "+amd64, "linux", "amd64", debian); got != nil {
		t.Errorf("no switch file: must stay on Go, got %v", got)
	}
}
