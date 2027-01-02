package updater

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"time"
)

// Vars so tests can point the updater at a local server.
var (
	repoURL = "https://github.com/D1nma/disk_check"
	apiURL  = "https://api.github.com/repos/D1nma/disk_check/releases/latest"
)

// releaseTag accepts vX.Y.Z (optionally with a -suffix). The tag comes from the
// GitHub API and is used to build a cache path, so anything else is refused.
var releaseTag = regexp.MustCompile(`^v[0-9]+(\.[0-9]+)*(-[0-9A-Za-z.]+)?$`)

// LatestRelease fetches the latest release tag from GitHub.
func LatestRelease() (string, error) {
	client := &http.Client{Timeout: 5 * time.Second}
	req, _ := http.NewRequest("GET", apiURL, nil)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("User-Agent", "disk-explorer")

	resp, err := client.Do(req)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()

	var payload struct {
		TagName string `json:"tag_name"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&payload); err != nil {
		return "", err
	}
	return payload.TagName, nil
}

// Available is what the background check found.
type Available struct {
	Tag string
	// Migration: no newer version, but the running one has a Rust build.
	Migration bool
}

// UpdateAvailable returns (latest, true) when a strictly newer version exists,
// or when the running one can be replaced by its Rust build. Returns false for
// dev builds or when the check fails.
func UpdateAvailable(current string) (Available, bool) {
	if current == "dev" || current == "" || !strings.HasPrefix(current, "v") {
		return Available{}, false
	}
	latest, err := LatestRelease()
	if err != nil || latest == "" {
		return Available{}, false
	}
	if latest == current {
		ok, err := MigrationAvailable(latest)
		return Available{Tag: latest, Migration: true}, ok && err == nil
	}
	return Available{Tag: latest}, Newer(latest, current)
}

// CheckEnabled reports whether the background update check may contact
// GitHub: it is off when DISK_EXPLORER_NO_UPDATE is set (air-gapped
// servers, package-managed installs, privacy).
func CheckEnabled() bool {
	return os.Getenv("DISK_EXPLORER_NO_UPDATE") == ""
}

// CanSelfUpdate reports whether the running binary can be replaced in place
// (its directory is writable). When it cannot (root-owned /usr/local/bin,
// package manager), the TUI only announces the release.
func CanSelfUpdate() bool {
	exe, err := os.Executable()
	if err != nil {
		return false
	}
	f, err := os.CreateTemp(filepath.Dir(exe), ".disk-explorer-write-test-*")
	if err != nil {
		return false
	}
	name := f.Name()
	f.Close()
	os.Remove(name)
	return true
}

// Newer reports whether release tag a is a strictly higher version than b
// (vMAJOR.MINOR.PATCH[-pre]; a pre-release sorts before its release). Tags
// that do not parse are never considered newer, so a malformed answer from
// the API cannot trigger a "downgrade".
func Newer(a, b string) bool {
	va, okA := parseVersion(a)
	vb, okB := parseVersion(b)
	if !okA || !okB {
		return false
	}
	for i := 0; i < 3; i++ {
		if va.num[i] != vb.num[i] {
			return va.num[i] > vb.num[i]
		}
	}
	switch {
	case va.pre == vb.pre:
		return false
	case va.pre == "":
		return true // release > its pre-release
	case vb.pre == "":
		return false
	}
	return va.pre > vb.pre
}

type version struct {
	num [3]int
	pre string
}

func parseVersion(s string) (version, bool) {
	var v version
	if !releaseTag.MatchString(s) {
		return v, false
	}
	s = strings.TrimPrefix(s, "v")
	if i := strings.IndexByte(s, '-'); i >= 0 {
		v.pre = s[i+1:]
		s = s[:i]
	}
	parts := strings.Split(s, ".")
	if len(parts) > 3 {
		return v, false
	}
	for i, p := range parts {
		n := 0
		for _, c := range p {
			n = n*10 + int(c-'0')
			if n > 1<<24 {
				return v, false
			}
		}
		v.num[i] = n
	}
	return v, true
}

// Prefetched is a verified binary waiting next to the running executable.
type Prefetched struct {
	Tag  string
	File string
	Rust bool // Rust build: Install saves the Go binary first
	// RustFailed: the release switches to Rust, but no Rust binary starts
	// here. File is the Go build.
	RustFailed bool
}

// Prefetch downloads the release binary for tag, verifies it against the
// release SHA256SUMS, and leaves it as a tempfile next to the running
// executable so Install can swap it in with an atomic rename. It does not
// touch the running binary.
//
// A switch release gives the Rust build if one runs here, else the Go build.
func Prefetch(tag string) (Prefetched, error) {
	return prefetch(tag, true)
}

// prefetch without goFallback returns errNoRustStarts instead of the Go build,
// for an installation that already runs it.
func prefetch(tag string, goFallback bool) (Prefetched, error) {
	if !releaseTag.MatchString(tag) {
		return Prefetched{}, fmt.Errorf("invalid release tag %q", tag)
	}
	exe, err := os.Executable()
	if err != nil {
		return Prefetched{}, err
	}
	tmpFile, err := os.CreateTemp(filepath.Dir(exe), "disk-explorer-*.tmp")
	if err != nil {
		return Prefetched{}, err
	}
	p := Prefetched{Tag: tag, File: tmpFile.Name()}
	tmpFile.Close()
	if err := fetchBest(tag, &p, goFallback); err != nil {
		os.Remove(p.File)
		return Prefetched{}, err
	}
	return p, nil
}

func fetchBest(tag string, p *Prefetched, goFallback bool) error {
	sums, err := fetchSums(tag)
	if err != nil {
		return err
	}
	if canMigrate() {
		if c := rustCandidates(sums, runtime.GOOS, runtime.GOARCH, "/"); len(c) > 0 {
			err := fetchRust(tag, c, sums, p.File)
			if !errors.Is(err, errNoRustStarts) {
				p.Rust = true
				return err
			}
			p.RustFailed = true
		}
	}
	if !goFallback {
		return errNoRustStarts
	}
	return downloadVerified(tag, goAsset(runtime.GOOS, runtime.GOARCH), sums, p.File)
}

func goAsset(goos, goarch string) string {
	return fmt.Sprintf("disk-explorer-%s-%s", goos, goarch)
}

// FetchBinary downloads the Go release binary of tag for goos/goarch into
// dest (overwritten), verifies it against the release SHA256SUMS and makes
// it executable. dest is removed on failure. Used to push the right binary to
// a remote host of another architecture.
func FetchBinary(tag, goos, goarch, dest string) error {
	if !releaseTag.MatchString(tag) {
		return fmt.Errorf("invalid release tag %q", tag)
	}
	sums, err := fetchSums(tag)
	if err != nil {
		os.Remove(dest)
		return err
	}
	return downloadVerified(tag, goAsset(goos, goarch), sums, dest)
}

func fetchSums(tag string) (string, error) {
	sums, err := fetchText(fmt.Sprintf("%s/releases/download/%s/SHA256SUMS", repoURL, tag))
	if err != nil {
		return "", fmt.Errorf("checksum list unavailable: %w", err)
	}
	return sums, nil
}

// downloadVerified fetches one asset into dest and makes it executable once
// its checksum matches. dest is removed on failure.
func downloadVerified(tag, name, sums, dest string) (err error) {
	defer func() {
		if err != nil {
			os.Remove(dest)
		}
	}()
	if err := downloadFile(fmt.Sprintf("%s/releases/download/%s/%s", repoURL, tag, name), dest); err != nil {
		return fmt.Errorf("download: %w", err)
	}
	if err := verifyChecksum(dest, name, sums); err != nil {
		return fmt.Errorf("checksum: %w", err)
	}
	return os.Chmod(dest, 0755)
}

// Install atomically replaces the running executable with the prefetched,
// already-verified file. The running process keeps its old inode (Linux and
// macOS semantics), so this is safe to call from inside the app. The Go binary
// is saved before a move to Rust; if that fails, nothing is replaced. The
// prefetched file never survives an error.
func Install(p Prefetched) error {
	exe, err := os.Executable()
	if err == nil && p.Rust {
		if err = backupRunning(exe); err != nil {
			err = fmt.Errorf("sauvegarde de la version Go impossible, rien n'est remplacé : %w", err)
		}
	}
	if err == nil {
		err = installTo(p.File, exe)
	}
	if err != nil {
		os.Remove(p.File)
	}
	return err
}

func installTo(file, dest string) error {
	if err := os.Chmod(file, 0755); err != nil {
		return err
	}
	return os.Rename(file, dest)
}

// SelfUpdate downloads, verifies and installs the release for tag over the
// running executable. The caller decides whether to restart the process.
func SelfUpdate(tag string) error { return selfUpdate(tag, true) }

// Migrate replaces the running Go build of tag with its Rust build. When no
// Rust binary starts here, Go stays in place and migrated is false.
func Migrate(tag string) (migrated bool, err error) {
	err = selfUpdate(tag, false)
	if errors.Is(err, errNoRustStarts) {
		return false, nil
	}
	return err == nil, err
}

func selfUpdate(tag string, goFallback bool) error {
	p, err := prefetch(tag, goFallback)
	if err != nil {
		return err
	}
	if err := Install(p); err != nil {
		return err
	}
	if p.Rust {
		fmt.Fprint(os.Stderr, MigrationMessage(tag))
		return nil
	}
	if p.RustFailed {
		fmt.Fprintf(os.Stderr, "La version Rust de %s ne démarre pas sur ce système : version Go conservée\n", tag)
	}
	fmt.Fprintf(os.Stderr, "Mise à jour installée : relancez %s pour utiliser %s\n", ProgramName(os.Args[0]), tag)
	return nil
}

// ProgramName is the name printed by -version and in "run it again" messages.
// Installed versions only accept an update that answers "disk-explorer <tag>",
// and they run it as disk-explorer-*.tmp: only a binary called dfwhy may
// answer with the new name.
func ProgramName(argv0 string) string {
	if strings.HasPrefix(filepath.Base(argv0), "dfwhy") {
		return "dfwhy"
	}
	return "disk-explorer"
}

func downloadFile(url, dest string) error {
	client := &http.Client{Timeout: 2 * time.Minute}
	req, err := http.NewRequest("GET", url, nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", "disk-explorer")

	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		return fmt.Errorf("HTTP %d pour %s", resp.StatusCode, url)
	}
	f, err := os.Create(dest)
	if err != nil {
		return err
	}
	if _, err := io.Copy(f, resp.Body); err != nil {
		f.Close()
		os.Remove(dest)
		return err
	}
	if err := f.Close(); err != nil {
		os.Remove(dest)
		return err
	}
	return nil
}

func fetchText(url string) (string, error) {
	client := &http.Client{Timeout: 10 * time.Second}
	resp, err := client.Get(url)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("HTTP %d pour %s", resp.StatusCode, url)
	}
	// The sums file is a few hundred bytes; cap the read so a bad server cannot fill memory.
	b, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	return string(b), err
}

func verifyChecksum(path, name, sums string) error {
	expected := ""
	for _, line := range strings.Split(sums, "\n") {
		fields := strings.Fields(line)
		if len(fields) == 2 && fields[1] == name {
			expected = fields[0]
			break
		}
	}
	if expected == "" {
		return fmt.Errorf("no checksum entry for %s", name)
	}

	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()

	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return err
	}
	actual := hex.EncodeToString(h.Sum(nil))
	if actual != expected {
		return fmt.Errorf("SHA256 attendu %s, obtenu %s", expected, actual)
	}
	return nil
}
