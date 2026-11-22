// Command portmirror forwards every TCP port a remote Linux host listens on to
// the same port on this machine, over one ssh connection.
//
// Ports keep their numbers, so http://app.localhost:8080 here reaches the
// remote port 8080 with its Host header intact, and a remote reverse proxy can
// still route by hostname.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func main() {
	exclude := flag.String("x", "", "comma-separated remote ports to skip, such as 5432,6379")
	interval := flag.Duration("i", 2*time.Second, "how often to rescan the remote listeners")
	flag.Usage = func() {
		fmt.Fprintf(os.Stderr, "usage: portmirror [-x ports] [-i interval] <ssh-host>\n")
		flag.PrintDefaults()
	}
	flag.Parse()
	if flag.NArg() != 1 {
		flag.Usage()
		os.Exit(2)
	}
	skip, err := parsePorts(*exclude)
	if err != nil {
		log.Fatalf("-x: %v", err)
	}
	log.SetFlags(log.Ltime)
	if err := run(flag.Arg(0), skip, *interval); err != nil {
		log.Fatal(err)
	}
}

func run(host string, skip map[int]bool, interval time.Duration) error {
	dir, err := os.MkdirTemp("", "portmirror")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	s := session{host: host, socket: filepath.Join(dir, "ctl")}

	// The master keeps the terminal so ssh can prompt for a password or host key.
	master := exec.Command("ssh", "-M", "-S", s.socket, "-N", "-o", "ControlPersist=no", host)
	master.Stdin, master.Stdout, master.Stderr = os.Stdin, os.Stdout, os.Stderr
	if err := master.Start(); err != nil {
		return err
	}
	exited := make(chan error, 1)
	go func() { exited <- master.Wait() }()

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	// Closing the master tears down every forward with it.
	defer func() {
		_ = master.Process.Signal(syscall.SIGTERM)
		<-exited
	}()

	for !s.ready() {
		select {
		case <-ctx.Done():
			return nil
		case err := <-exited:
			exited <- err
			return fmt.Errorf("ssh exited before connecting: %v", err)
		case <-time.After(200 * time.Millisecond):
		}
	}
	log.Printf("connected to %s, mirroring its listening ports", host)

	m := mirror{session: s, skip: skip, active: map[int]string{}, warned: map[int]bool{}}
	tick := time.NewTicker(interval)
	defer tick.Stop()
	for {
		if want, err := s.listeners(); err != nil {
			log.Printf("scan failed: %v", err)
		} else {
			m.reconcile(want)
		}
		select {
		case <-ctx.Done():
			return nil
		case err := <-exited:
			exited <- err
			return fmt.Errorf("ssh connection closed: %v", err)
		case <-tick.C:
		}
	}
}

// session runs commands through an ssh ControlMaster socket, so each call
// reuses the one authenticated connection.
type session struct {
	host   string
	socket string
}

func (s session) ssh(args ...string) (string, error) {
	full := append([]string{"-S", s.socket}, args...)
	full = append(full, s.host)
	return s.output(exec.Command("ssh", full...))
}

func (s session) output(cmd *exec.Cmd) (string, error) {
	out, err := cmd.CombinedOutput()
	if err != nil {
		return "", fmt.Errorf("%v: %s", err, strings.TrimSpace(string(out)))
	}
	return string(out), nil
}

func (s session) ready() bool {
	_, err := s.ssh("-O", "check")
	return err == nil
}

func (s session) listeners() (map[int]string, error) {
	out, err := s.output(exec.Command("ssh", "-S", s.socket, s.host, "ss", "-Htln"))
	if err != nil {
		return nil, err
	}
	return parseListeners(out), nil
}

// forwardSpec binds both loopback addresses here, because macOS resolves
// *.localhost to ::1 before 127.0.0.1.
func forwardSpec(port int, target string) string {
	return fmt.Sprintf("localhost:%d:%s:%d", port, target, port)
}

type mirror struct {
	session
	skip map[int]bool
	// active maps each forwarded port to the remote address it reaches.
	active map[int]string
	// warned holds ports already reported as unforwardable, so a port that
	// stays blocked is logged once rather than on every scan.
	warned map[int]bool
}

func (m *mirror) reconcile(want map[int]string) {
	// Close forwards whose remote listener went away or moved
	for port, target := range m.active {
		if want[port] == target {
			continue
		}
		if _, err := m.ssh("-O", "cancel", "-L", forwardSpec(port, target)); err != nil {
			log.Printf("! %d: cancel failed: %v", port, err)
		}
		delete(m.active, port)
		log.Printf("- %d", port)
	}
	for port := range m.warned {
		if _, ok := want[port]; !ok {
			delete(m.warned, port)
		}
	}

	// Open forwards for new listeners
	for _, port := range sortedPorts(want) {
		target := want[port]
		if _, ok := m.active[port]; ok || m.skip[port] {
			continue
		}
		if localInUse(port) {
			m.warn(port, "local port is in use, skipped until it frees up")
			continue
		}
		if _, err := m.ssh("-O", "forward", "-L", forwardSpec(port, target)); err != nil {
			m.warn(port, err.Error())
			continue
		}
		m.active[port] = target
		delete(m.warned, port)
		log.Printf("+ %d -> %s:%d", port, target, port)
	}
}

func (m *mirror) warn(port int, msg string) {
	if !m.warned[port] {
		m.warned[port] = true
		log.Printf("! %d: %s", port, msg)
	}
}

// localInUse dials instead of binding: macOS lets a loopback bind shadow a
// server on the wildcard address, so a successful bind proves nothing.
func localInUse(port int) bool {
	for _, host := range []string{"127.0.0.1", "::1"} {
		conn, err := net.DialTimeout("tcp", net.JoinHostPort(host, strconv.Itoa(port)), 200*time.Millisecond)
		if err == nil {
			conn.Close()
			return true
		}
	}
	return false
}

// parseListeners reads `ss -Htln` output and maps each port worth mirroring to
// the remote address the forward should connect to.
//
// Privileged ports other than 80 and 443 are system services such as sshd and
// the DNS stub, not development servers.
func parseListeners(out string) map[int]string {
	type choice struct {
		target string
		rank   int
	}
	best := map[int]choice{}
	for line := range strings.SplitSeq(out, "\n") {
		fields := strings.Fields(line)
		if len(fields) < 4 {
			continue
		}
		local := fields[3]
		i := strings.LastIndex(local, ":")
		if i < 0 {
			continue
		}
		port, err := strconv.Atoi(local[i+1:])
		if err != nil || (port < 1024 && port != 80 && port != 443) {
			continue
		}
		addr := strings.Trim(local[:i], "[]")
		// Drop the interface suffix, as in 127.0.0.53%lo.
		addr, _, _ = strings.Cut(addr, "%")

		// Prefer 127.0.0.1, which reaches both wildcard and IPv4 loopback
		// listeners, then ::1, then whatever specific address the service chose.
		var c choice
		switch addr {
		case "*", "0.0.0.0", "::", "127.0.0.1", "::ffff:127.0.0.1":
			c = choice{"127.0.0.1", 0}
		case "::1":
			c = choice{"[::1]", 1}
		default:
			if strings.Contains(addr, ":") {
				addr = "[" + addr + "]"
			}
			c = choice{addr, 2}
		}
		if prev, ok := best[port]; !ok || c.rank < prev.rank {
			best[port] = c
		}
	}
	targets := make(map[int]string, len(best))
	for port, c := range best {
		targets[port] = c.target
	}
	return targets
}

func parsePorts(list string) (map[int]bool, error) {
	ports := map[int]bool{}
	for field := range strings.SplitSeq(list, ",") {
		if field = strings.TrimSpace(field); field == "" {
			continue
		}
		port, err := strconv.Atoi(field)
		if err != nil {
			return nil, fmt.Errorf("invalid port %q", field)
		}
		ports[port] = true
	}
	return ports, nil
}

func sortedPorts(m map[int]string) []int {
	ports := make([]int, 0, len(m))
	for port := range m {
		ports = append(ports, port)
	}
	sort.Ints(ports)
	return ports
}
