package scanner

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"syscall"
	"testing"
)

// Lowering the hard limit cannot be undone in the test process.
func TestScanLowDescriptorLimit(t *testing.T) {
	var inherited syscall.Rlimit
	if err := syscall.Getrlimit(syscall.RLIMIT_NOFILE, &inherited); err != nil {
		t.Fatal(err)
	}
	if inherited.Max < 24 {
		t.Skipf("low-limit fixture requires a hard limit of at least 24, got %d", inherited.Max)
	}
	const child = "DISK_EXPLORER_TEST_NOFILE"
	if os.Getenv(child) != "1" {
		cmd := exec.Command(os.Args[0], "-test.run=^TestScanLowDescriptorLimit$")
		cmd.Env = append(os.Environ(), child+"=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("limited scanner: %v\n%s", err, out)
		}
		return
	}
	runtime.GOMAXPROCS(8)
	root := t.TempDir()
	for i := 0; i < 100; i++ {
		d := filepath.Join(root, fmt.Sprint(i))
		if err := os.Mkdir(d, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(d, "file"), []byte("x"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	for _, limit := range []uint64{64, 24} {
		if limit > inherited.Max {
			continue
		}
		if err := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &syscall.Rlimit{Cur: limit, Max: limit}); err != nil {
			t.Fatal(err)
		}
		before := availableWorkers(64)
		var held []*os.File
		for i := 0; i < 4; i++ {
			f, err := os.Open(os.DevNull)
			if err != nil {
				t.Fatal(err)
			}
			held = append(held, f)
		}
		if got := availableWorkers(64); got < 1 || got > int(limit)-8-4 || got != before-4 {
			t.Fatalf("limit %d: before=%d, with four extra descriptors=%d", limit, before, got)
		}
		for _, workers := range []int{0, 1, 64} {
			p := finalOf(t, root, ScanOptions{Workers: workers})
			if p.Err != nil || p.Root == nil || p.Files != 100 || p.Dirs != 100 || p.ErrorCount != 0 || p.Root.Incomplete() {
				t.Fatalf("limit %d workers %d: files=%d dirs=%d err=%v errors=%v", limit, workers, p.Files, p.Dirs, p.Err, p.Errors)
			}
		}
		for _, f := range held {
			f.Close()
		}
	}
}
