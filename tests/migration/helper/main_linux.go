// Command helper plays the outside world for tests/migration: GitHub over
// HTTPS, curl (absent from base images) and a user in front of the TUI. It is
// never part of a release.
package main

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"fmt"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

func main() {
	log.SetFlags(0)
	if filepath.Base(os.Args[0]) == "curl" {
		curl(os.Args[1:])
		return
	}
	switch arg := os.Args[2:]; os.Args[1] {
	case "gen": // DIR
		gen(arg[0])
	case "serve": // CERTDIR WWW LOG ADDRFILE
		serve(arg[0], arg[1], arg[2], arg[3])
	case "tui": // OUT [TEXT KEYS]... -- COMMAND...
		tui(arg)
	}
}

func must(err error) {
	if err != nil {
		log.Fatal("helper: ", err)
	}
}

// gen writes a certificate for GitHub, trusted only inside the sandbox.
func gen(dir string) {
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	must(err)
	tpl := &x509.Certificate{
		SerialNumber:          big.NewInt(time.Now().UnixNano()),
		Subject:               pkix.Name{CommonName: "disk-explorer test CA"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		DNSNames:              []string{"github.com", "api.github.com"},
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageCertSign,
	}
	der, err := x509.CreateCertificate(rand.Reader, tpl, tpl, &key.PublicKey, key)
	must(err)
	keyDER, err := x509.MarshalECPrivateKey(key)
	must(err)
	must(os.WriteFile(filepath.Join(dir, "ca.pem"), pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o644))
	must(os.WriteFile(filepath.Join(dir, "key.pem"), pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER}), 0o644))
}

// serve is an HTTPS proxy (HTTPS_PROXY) that answers itself for GitHub and
// refuses every other host: programs keep their real URLs. WWW/latest holds the
// tag of the latest release, WWW/<tag>/ its files. Every request is appended to
// logPath; the address of the proxy is written to addrPath.
func serve(certs, www, logPath, addrPath string) {
	cert, err := tls.LoadX509KeyPair(filepath.Join(certs, "ca.pem"), filepath.Join(certs, "key.pem"))
	must(err)
	var mu sync.Mutex
	record := func(line string) {
		mu.Lock()
		defer mu.Unlock()
		f, err := os.OpenFile(logPath, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
		must(err)
		fmt.Fprintln(f, line)
		f.Close()
	}
	github := make(tunnels)
	proxy := func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodConnect || r.Host != "github.com:443" && r.Host != "api.github.com:443" {
			record("REFUSED " + r.Host)
			http.Error(w, "refused", http.StatusForbidden)
			return
		}
		conn, _, err := w.(http.Hijacker).Hijack()
		must(err)
		fmt.Fprint(conn, "HTTP/1.1 200 OK\r\n\r\n")
		github <- tls.Server(conn, &tls.Config{Certificates: []tls.Certificate{cert}})
	}
	handler := func(w http.ResponseWriter, r *http.Request) {
		record(r.Host + r.URL.Path)
		if r.Host == "api.github.com" && r.URL.Path == "/repos/D1nma/disk_check/releases/latest" {
			tag, err := os.ReadFile(filepath.Join(www, "latest"))
			must(err)
			fmt.Fprintf(w, "{\n  \"tag_name\": \"%s\",\n  \"draft\": false\n}\n", strings.TrimSpace(string(tag)))
			return
		}
		name, ok := strings.CutPrefix(r.URL.Path, "/D1nma/disk_check/releases/download/")
		body, err := os.ReadFile(filepath.Join(www, filepath.Clean("/"+name)))
		if r.Host != "github.com" || !ok || err != nil {
			http.NotFound(w, r)
			return
		}
		w.Write(body)
	}
	go func() { must(http.Serve(github, http.HandlerFunc(handler))) }()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	must(err)
	must(os.WriteFile(addrPath+".tmp", []byte(ln.Addr().String()), 0o644))
	must(os.Rename(addrPath+".tmp", addrPath))
	must(http.Serve(ln, http.HandlerFunc(proxy)))
}

// tunnels is the listener of the GitHub side of the proxy.
type tunnels chan net.Conn

func (t tunnels) Accept() (net.Conn, error) { return <-t, nil }
func (t tunnels) Close() error              { return nil }
func (t tunnels) Addr() net.Addr            { return &net.TCPAddr{} }

// curl supports the options used by the Rust updater, install.sh and
// disk-explorer.sh, with real certificate verification.
func curl(args []string) {
	var out, url string
	for i := 0; i < len(args); i++ {
		switch a := args[i]; {
		case a == "-o":
			i++
			out = args[i]
		case a == "-H" || a == "-A" || a == "--max-time":
			i++
		case !strings.HasPrefix(a, "-"):
			url = a
		}
	}
	resp, err := http.Get(url)
	must(err)
	defer resp.Body.Close()
	if resp.StatusCode >= 400 {
		log.Printf("curl: (22) The requested URL returned error: %d", resp.StatusCode)
		os.Exit(22)
	}
	w := os.Stdout
	if out != "" {
		w, err = os.Create(out)
		must(err)
	}
	_, err = io.Copy(w, resp.Body)
	must(err)
	must(w.Close())
}

// tui runs a command in a terminal; for each pair, it waits for TEXT on the
// screen then types KEYS. The raw output goes to OUT.
func tui(args []string) {
	out, steps := args[0], args[1:]
	var command []string
	for i, a := range steps {
		if a == "--" {
			steps, command = steps[:i], steps[i+1:]
			break
		}
	}
	ptmx, err := os.OpenFile("/dev/ptmx", os.O_RDWR|syscall.O_NOCTTY, 0)
	must(err)
	must(unix.IoctlSetPointerInt(int(ptmx.Fd()), unix.TIOCSPTLCK, 0))
	n, err := unix.IoctlGetInt(int(ptmx.Fd()), unix.TIOCGPTN)
	must(err)
	tty, err := os.OpenFile(fmt.Sprintf("/dev/pts/%d", n), os.O_RDWR|syscall.O_NOCTTY, 0)
	must(err)
	must(unix.IoctlSetWinsize(int(ptmx.Fd()), unix.TIOCSWINSZ, &unix.Winsize{Row: 40, Col: 200}))

	cmd := exec.Command(command[0], command[1:]...)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = tty, tty, tty
	cmd.Env = append(os.Environ(), "TERM=xterm-256color")
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true, Setctty: true}
	must(cmd.Start())
	tty.Close()

	var mu sync.Mutex
	var screen []byte
	go func() {
		buf := make([]byte, 64<<10)
		for {
			n, err := ptmx.Read(buf)
			// Answer like a terminal: until then, the Go TUI swallows the keys.
			if bytes.Contains(buf[:n], []byte("\x1b[6n")) {
				ptmx.WriteString("\x1b[1;1R")
			}
			mu.Lock()
			screen = append(screen, buf[:n]...)
			mu.Unlock()
			if err != nil {
				return
			}
		}
	}()
	save := func() {
		mu.Lock()
		defer mu.Unlock()
		must(os.WriteFile(out, screen, 0o644))
	}
	fail := func(what string) {
		cmd.Process.Kill()
		save()
		log.Fatalf("helper: %s: %v", what, command)
	}
	seen := 0
	for i := 0; i+1 < len(steps); i += 2 {
		if steps[i] == "" { // nothing to see: give it time to do something wrong
			time.Sleep(2 * time.Second)
		}
		for deadline := time.Now().Add(20 * time.Second); ; time.Sleep(20 * time.Millisecond) {
			mu.Lock()
			pos := bytes.Index(screen[seen:], []byte(steps[i]))
			if pos >= 0 {
				seen += pos + len(steps[i])
			}
			mu.Unlock()
			if pos >= 0 {
				break
			}
			if time.Now().After(deadline) {
				fail("never displayed " + steps[i])
			}
		}
		// Let the program finish drawing and start reading its keys.
		time.Sleep(200 * time.Millisecond)
		_, err := ptmx.WriteString(steps[i+1])
		must(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err := <-done:
		save()
		must(err)
	case <-time.After(20 * time.Second):
		fail("still running")
	}
}
