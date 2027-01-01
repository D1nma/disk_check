package updater

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"time"
)

// Migration to the Rust build. This Go version is a "bridge": it works as
// before, and replaces itself with the Rust binary once a release says so.

// SwitchAsset is the release file that turns the migration on. Publishing Rust
// binaries is not enough: they can be offered for testing without moving
// every Go installation. scripts/release-sums.sh adds it.
const SwitchAsset = "disk-explorer-rust-switch"

// Files kept next to the executable. The Rust build uses the same names
// (rust/src/updater.rs): --rollback renames the backup over the executable and
// leaves the hold file, which keeps this installation on Go.
const (
	backupSuffix = ".go-backup"
	holdSuffix   = ".go-hold"
)

// minGlibc is updater::MIN_GLIBC of the Rust build.
var minGlibc = [2]int{2, 31}

// startTimeout bounds the trial run of a downloaded binary.
var startTimeout = 5 * time.Second

// errNoRustStarts means every Rust binary was verified but none runs here.
var errNoRustStarts = errors.New("aucun binaire Rust de la release ne démarre sur ce système")

func rustSupported(goos, goarch string) bool {
	return goos == "linux" && (goarch == "amd64" || goarch == "arm64")
}

// HoldFile returns the path of the file that keeps this installation on Go,
// and whether it exists.
func HoldFile() (string, bool) {
	exe, err := os.Executable()
	if err != nil {
		return "", false
	}
	_, err = os.Lstat(exe + holdSuffix)
	return exe + holdSuffix, err == nil
}

// canMigrate reports whether this installation may move to Rust at all. It
// uses no network.
func canMigrate() bool {
	_, held := HoldFile()
	return rustSupported(runtime.GOOS, runtime.GOARCH) && !held
}

// MigrationAvailable reports whether tag, the version already running, also
// offers the Rust build: an older Go release that skipped the bridge lands on
// the Go binary of the switch release itself.
func MigrationAvailable(tag string) (bool, error) {
	if !canMigrate() || !releaseTag.MatchString(tag) {
		return false, nil
	}
	sums, err := fetchSums(tag)
	if err != nil {
		return false, err
	}
	return len(rustCandidates(sums, runtime.GOOS, runtime.GOARCH, "/")) > 0, nil
}

// rustCandidates lists the Rust assets of a switch release that suit the
// system under root, best first. Empty when the release does not switch.
func rustCandidates(sums, goos, goarch, root string) []string {
	if !rustSupported(goos, goarch) || !hasAsset(sums, SwitchAsset) {
		return nil
	}
	musl := fmt.Sprintf("disk-explorer-rust-%s-%s", goos, goarch)
	var names []string
	if v, ok := detectGlibc(root, goarch); ok && (v[0] > minGlibc[0] || v[0] == minGlibc[0] && v[1] >= minGlibc[1]) {
		names = append(names, musl+"-gnu")
	}
	names = append(names, musl)
	var published []string
	for _, n := range names {
		if hasAsset(sums, n) {
			published = append(published, n)
		}
	}
	return published
}

func hasAsset(sums, name string) bool {
	for _, line := range strings.Split(sums, "\n") {
		if f := strings.Fields(line); len(f) == 2 && f[1] == name {
			return true
		}
	}
	return false
}

// fetchRust downloads to dest the first candidate that runs here. A download
// or checksum error stops there: only a verified binary that does not start
// is a reason to try the next one.
func fetchRust(tag string, candidates []string, sums, dest string) error {
	for _, name := range candidates {
		if err := downloadVerified(tag, name, sums, dest); err != nil {
			return err
		}
		if startsHere(dest, tag) {
			return nil
		}
	}
	os.Remove(dest)
	return errNoRustStarts
}

// startsHere runs the verified binary: it must start on this system and be
// the expected release.
func startsHere(path, tag string) bool {
	ctx, cancel := context.WithTimeout(context.Background(), startTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, path, "-version")
	cmd.WaitDelay = time.Second
	out, err := cmd.Output()
	return err == nil && string(out) == "disk-explorer "+tag+"\n"
}

var glibcBanner = regexp.MustCompile(`GNU C Library \([^\n\x00]*? release version ([0-9]{1,6})\.([0-9]{1,6})`)

// detectGlibc returns the glibc version of the system under root ("/" except
// in tests). Same rule as updater::detect_glibc in the Rust build: start from
// the loader the glibc binary would use, and require the libc next to it to
// identify itself (Alpine's gcompat installs a loader over musl).
func detectGlibc(root, goarch string) ([2]int, bool) {
	var none [2]int
	loader := map[string]string{
		"amd64": "lib64/ld-linux-x86-64.so.2",
		"arm64": "lib/ld-linux-aarch64.so.1",
	}[goarch]
	if loader == "" {
		return none, false
	}
	loader, err := filepath.EvalSymlinks(filepath.Join(root, loader))
	if err != nil {
		return none, false
	}
	libc := filepath.Join(filepath.Dir(loader), "libc.so.6")
	fi, err := os.Stat(libc)
	if err != nil || !fi.Mode().IsRegular() || fi.Size() > 64<<20 {
		return none, false
	}
	data, err := os.ReadFile(libc)
	if err != nil {
		return none, false
	}
	return parseGlibcBanner(data)
}

func parseGlibcBanner(libc []byte) ([2]int, bool) {
	m := glibcBanner.FindSubmatch(libc)
	if m == nil {
		return [2]int{}, false
	}
	major, _ := strconv.Atoi(string(m[1])) // at most 6 digits
	minor, _ := strconv.Atoi(string(m[2]))
	return [2]int{major, minor}, true
}

// backupRunning copies the running Go binary next to exe, for --rollback. It
// reads /proc/self/exe: exe itself may have been replaced since the start.
func backupRunning(exe string) error {
	return backupFrom("/proc/self/exe", exe+backupSuffix)
}

func backupFrom(src, dest string) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	tmp, err := os.CreateTemp(filepath.Dir(dest), "disk-explorer-*.tmp")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name()) // no-op once renamed
	_, err = io.Copy(tmp, in)
	err = errors.Join(err, tmp.Chmod(0o755), tmp.Sync(), tmp.Close())
	if err != nil {
		return err
	}
	return os.Rename(tmp.Name(), dest)
}

// MigrationMessage tells the user what changed and how to go back.
func MigrationMessage(tag string) string {
	exe, err := os.Executable()
	if err != nil {
		exe = "disk-explorer"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "disk-explorer %s (version Rust) installé. Historique et options inchangés.\n", tag)
	fmt.Fprintf(&b, "Version Go conservée : %s\n", exe+backupSuffix)
	fmt.Fprintf(&b, "Retour à la version Go : %s --rollback\n", exe)
	if _, err := exec.LookPath("curl"); err != nil {
		b.WriteString("Attention : curl est absent ; la version Rust en a besoin pour ses prochaines mises à jour.\n")
	}
	return b.String()
}
