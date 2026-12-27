package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/D1nma/disk_check/internal/scanner"
)

func runCLI(t *testing.T, args ...string) (int, string, string) {
	t.Helper()
	var out, errb bytes.Buffer
	code := run(args, &out, &errb)
	return code, out.String(), errb.String()
}

func testTree(t *testing.T) string {
	t.Helper()
	t.Setenv("DISK_EXPLORER_STATE_DIR", t.TempDir())
	t.Setenv("DISK_EXPLORER_NO_UPDATE", "1")
	dir := t.TempDir()
	os.MkdirAll(filepath.Join(dir, "logs"), 0o755)
	os.WriteFile(filepath.Join(dir, "logs", "app.log"), make([]byte, 2<<20), 0o644)
	os.WriteFile(filepath.Join(dir, "small"), make([]byte, 4096), 0o644)
	return dir
}

func TestUsageErrorsExit64(t *testing.T) {
	for _, args := range [][]string{
		{"--mode", "partiton", "."},
		{"--scan-workers", "-1"},
		{"--scan-workers", "65"},
		{"--scan-workers", "99"},
		{"--top", "0"},
		{"--no-such-flag"},
		{"a", "b"},
	} {
		if code, _, _ := runCLI(t, args...); code != exitUsage {
			t.Errorf("%v: exit %d, want %d", args, code, exitUsage)
		}
	}
}

func TestScanWorkersCLI(t *testing.T) {
	dir := testTree(t)
	for _, n := range []string{"0", "1", "64"} {
		code, _, stderr := runCLI(t, "--no-snapshot", "--scan-workers", n, "--json", dir)
		if code != exitOK {
			t.Errorf("--scan-workers %s: exit %d, stderr %s", n, code, stderr)
		}
	}
}

func TestMissingPathIsFatal(t *testing.T) {
	t.Setenv("DISK_EXPLORER_STATE_DIR", t.TempDir())
	for _, mode := range []string{"--summary", "--tree", "--json"} {
		code, out, errOut := runCLI(t, mode, "/does/not/exist")
		if code != exitFatal || !strings.Contains(errOut, "introuvable") {
			t.Errorf("%s: exit %d stderr %q stdout %q", mode, code, errOut, out)
		}
	}
}

func TestSummaryTreeAndJSON(t *testing.T) {
	dir := testTree(t)
	code, out, _ := runCLI(t, "--summary", dir)
	if code != exitOK || !strings.Contains(out, "logs/") || !strings.Contains(out, "logs/app.log") {
		t.Fatalf("summary: exit %d\n%s", code, out)
	}
	code, out, _ = runCLI(t, "--tree", dir)
	if code != exitOK || !strings.Contains(out, "└── ") {
		t.Fatalf("tree: exit %d\n%s", code, out)
	}
	code, out, _ = runCLI(t, "--json", dir)
	var js map[string]any
	if code != exitOK || json.Unmarshal([]byte(out), &js) != nil || js["path"] != dir {
		t.Fatalf("json: exit %d\n%s", code, out)
	}
}

func TestPipedOutputFallsBackToSummary(t *testing.T) {
	dir := testTree(t)
	code, out, _ := runCLI(t, dir) // stdout is a buffer, not a terminal
	if code != exitOK || !strings.Contains(out, "RAPPORT DISQUE") {
		t.Fatalf("exit %d\n%s", code, out)
	}
}

func TestGrowthAppearsOnSecondRun(t *testing.T) {
	dir := testTree(t)
	if code, _, _ := runCLI(t, "--summary", dir); code != exitOK {
		t.Fatal("first run failed")
	}
	os.WriteFile(filepath.Join(dir, "logs", "app.log"), make([]byte, 6<<20), 0o644)
	_, out, _ := runCLI(t, "--summary", dir)
	if !strings.Contains(out, "CROISSANCE DEPUIS") || !strings.Contains(out, "+4.0 MiB  logs/app.log") {
		t.Fatalf("growth missing on second run:\n%s", out)
	}
	t.Setenv("DISK_EXPLORER_NO_SNAPSHOT", "1")
	_, out, _ = runCLI(t, "--summary", dir)
	if strings.Contains(out, "CROISSANCE") {
		t.Fatal("DISK_EXPLORER_NO_SNAPSHOT must disable history")
	}
}

func TestPartialScanExit2(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root bypasses permissions")
	}
	dir := testTree(t)
	secret := filepath.Join(dir, "secret")
	os.Mkdir(secret, 0o755)
	os.Chmod(secret, 0)
	t.Cleanup(func() { os.Chmod(secret, 0o755) })
	code, out, _ := runCLI(t, "--summary", dir)
	if code != exitPartial || !strings.Contains(out, "SCAN INCOMPLET") {
		t.Fatalf("exit %d\n%s", code, out)
	}
}

func TestReportWritesFile(t *testing.T) {
	dir := testTree(t)
	outDir := t.TempDir()
	code, out, _ := runCLI(t, "--report", "--report-dir", outDir, dir)
	if code != exitOK || !strings.Contains(out, "Rapport créé") {
		t.Fatalf("exit %d %s", code, out)
	}
	files, _ := filepath.Glob(filepath.Join(outDir, "Report_*.txt"))
	if len(files) != 1 {
		t.Fatalf("report files: %v", files)
	}
}

// A crafted import must not steer --report outside --report-dir through the
// de_host metadata: it is part of the report file name.
func TestReportImportHostCannotEscapeReportDir(t *testing.T) {
	t.Setenv("DISK_EXPLORER_STATE_DIR", t.TempDir())
	t.Setenv("DISK_EXPLORER_NO_UPDATE", "1")
	base := t.TempDir()
	reportDir := filepath.Join(base, "reports")
	importFile := filepath.Join(base, "scan.json")
	payload := `[1,2,{"progname":"x","de_host":"x/../../pwn"},[{"name":"/var","dsize":4096},{"name":"f","dsize":1}]]`
	if err := os.WriteFile(importFile, []byte(payload), 0o644); err != nil {
		t.Fatal(err)
	}
	code, out, errOut := runCLI(t, "--import", importFile, "--report", "--report-dir", reportDir)
	if code != exitOK {
		t.Fatalf("exit %d stdout %q stderr %q", code, out, errOut)
	}
	inside, _ := filepath.Glob(filepath.Join(reportDir, "Report_*.txt"))
	if len(inside) != 1 {
		t.Fatalf("reports inside report dir: %v (stdout %q)", inside, out)
	}
	outside, _ := filepath.Glob(filepath.Join(base, "*.txt"))
	if len(outside) != 0 {
		t.Fatalf("report escaped report dir: %v", outside)
	}
}

func TestReportSafeNameAndNoOverwrite(t *testing.T) {
	src := &source{
		res:      scanner.ScanProgress{Root: &scanner.Node{Name: "/var", IsDir: true}},
		host:     strings.Repeat("a/", 200),
		imported: true,
	}
	if safe := reportSafeName(src); len(safe) > 80 || strings.ContainsAny(safe, "/.") {
		t.Fatalf("unsafe report name %q", safe)
	}
	cfg := &config{reportDir: t.TempDir(), topN: 20}
	first, err := writeReport(cfg, src)
	if err != nil {
		t.Fatal(err)
	}
	second, err := writeReport(cfg, src)
	if err != nil {
		t.Fatal(err)
	}
	if first == second {
		t.Fatalf("second report overwrote the first: %s", first)
	}
	for _, path := range []string{first, second} {
		if _, err := os.Stat(path); err != nil {
			t.Fatal(err)
		}
	}
}
