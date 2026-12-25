// Command portmirror forwards every TCP port a remote Linux host listens on to
// the same port on this machine, over one ssh connection.
//
// Ports keep their numbers, so http://app.localhost:8080 here reaches the
// remote port 8080 with its Host header intact, and a remote reverse proxy can
// still route by hostname.
package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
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
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, flag.Arg(0), skip, *interval); ctx.Err() == nil {
		log.Fatal(err)
	}
}

// run mirrors host until ctx or the ssh connection ends, and returns which.
func run(ctx context.Context, host string, skip map[int]bool, interval time.Duration) error {
	dir, err := os.MkdirTemp("", "portmirror")
	if err != nil {
		return err
	}
	defer func() { _ = os.RemoveAll(dir) }()

	// connected ends with ctx or with the master, whichever ends first, and stops
	// every ssh client of the master.
	connected, disconnect := context.WithCancelCause(ctx)
	defer disconnect(nil)
	s := session{connected: connected, host: host, dir: dir}

	// The master keeps the terminal so ssh can prompt for a password or host key.
	// The keepalives end it within 20 seconds of losing the network.
	master := exec.CommandContext(ctx, "ssh", "-M", "-S", s.control(), "-N",
		"-o", "ControlPersist=no", "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3", host)
	master.Stdin, master.Stdout, master.Stderr = os.Stdin, os.Stdout, os.Stderr
	// SIGTERM lets ssh restore the terminal it may be prompting on, but on a dead
	// network ssh then still waits for the host.
	master.Cancel = func() error { return master.Process.Signal(syscall.SIGTERM) }
	master.WaitDelay = time.Second
	if err := master.Start(); err != nil {
		return err
	}
	exited := make(chan struct{})
	go func() {
		disconnect(fmt.Errorf("ssh connection closed: %v", master.Wait()))
		close(exited)
	}()
	// The end of the master also ends every relay that runs through it.
	defer func() { <-exited }()

	for !s.ready() {
		select {
		case <-connected.Done():
			return context.Cause(connected)
		case <-time.After(200 * time.Millisecond):
		}
	}
	log.Printf("connected to %s, mirroring its listening ports", host)

	m := mirror{session: s, skip: skip, active: map[int]forward{}, warned: map[int]bool{}}
	tick := time.NewTicker(interval)
	defer tick.Stop()
	for {
		want, err := s.listeners()
		if connected.Err() != nil {
			return context.Cause(connected)
		}
		if err != nil {
			log.Printf("scan failed: %v", err)
		} else {
			m.reconcile(want)
		}
		select {
		case <-connected.Done():
		case <-tick.C:
		}
	}
}

// session runs commands through an ssh ControlMaster socket, so each call
// reuses the one authenticated connection.
// The commands end with connected.
// dir holds the control socket and a socket for each forwarded port.
type session struct {
	connected context.Context
	host      string
	dir       string
}

func (s session) control() string {
	return filepath.Join(s.dir, "ctl")
}

// command runs ssh so that it reaches the host only through the master.
// It reads no config, where a ControlMaster setting would make it log in on its
// own, and once the master is gone it fails instead of connecting by itself.
func (s session) command(args ...string) *exec.Cmd {
	full := append([]string{"-F", "none", "-o", "ProxyCommand=false", "-S", s.control()}, args...)
	return exec.CommandContext(s.connected, "ssh", append(full, s.host)...)
}

func (s session) ready() bool {
	return s.command("-O", "check").Run() == nil
}

func (s session) listeners() (map[int]string, error) {
	cmd := s.command()
	cmd.Args = append(cmd.Args, "ss", "-Htln")
	cmd.Stderr = os.Stderr
	out, err := cmd.Output()
	if err != nil {
		return nil, err
	}
	return parseListeners(string(out)), nil
}

// forward is one mirrored port: local listeners whose connections are relayed
// to socket, where the master takes them on to target on the remote host.
type forward struct {
	target    string
	socket    string
	listeners []net.Listener
}

func (f forward) spec(port int) string {
	return fmt.Sprintf("%s:%s:%d", f.socket, f.target, port)
}

func (f forward) stopListening() {
	for _, ln := range f.listeners {
		_ = ln.Close()
	}
}

// listenAddrs returns the local addresses that serve port.
//
// macOS lets an unprivileged process bind a port below 1024 only on the
// wildcard address, so such a port listens on every interface and relays only
// loopback peers.
// Other ports listen on both loopback addresses, because macOS resolves
// *.localhost to ::1 before 127.0.0.1.
// A machine with IPv6 turned off has no ::1.
func listenAddrs(port int) ([]string, error) {
	p := strconv.Itoa(port)
	if port < 1024 {
		return []string{":" + p}, nil
	}
	local, err := net.InterfaceAddrs()
	if err != nil {
		return nil, err
	}
	var addrs []string
	for _, addr := range local {
		if ip, _, _ := strings.Cut(addr.String(), "/"); ip == "127.0.0.1" || ip == "::1" {
			addrs = append(addrs, net.JoinHostPort(ip, p))
		}
	}
	return addrs, nil
}

func (s session) open(port int, target string) (forward, error) {
	addrs, err := listenAddrs(port)
	if err != nil {
		return forward{}, err
	}
	f := forward{target: target, socket: filepath.Join(s.dir, strconv.Itoa(port))}
	for _, addr := range addrs {
		ln, err := net.Listen("tcp", addr)
		if err != nil {
			f.stopListening()
			return forward{}, err
		}
		f.listeners = append(f.listeners, ln)
	}
	if out, err := s.command("-O", "forward", "-L", f.spec(port)).CombinedOutput(); err != nil {
		f.stopListening()
		return forward{}, fmt.Errorf("%v: %s", err, bytes.TrimSpace(out))
	}
	for _, ln := range f.listeners {
		go serve(ln, f.socket)
	}
	return f, nil
}

func (s session) close(port int, f forward) {
	f.stopListening()
	_ = s.command("-O", "cancel", "-L", f.spec(port)).Run()
	// The master leaves the socket file behind and could not listen on it again.
	_ = os.Remove(f.socket)
}

func serve(ln net.Listener, socket string) {
	for {
		conn, err := ln.Accept()
		if err != nil {
			if !errors.Is(err, net.ErrClosed) {
				log.Printf("! %s: %v", ln.Addr(), err)
			}
			return
		}
		go relay(conn.(*net.TCPConn), socket)
	}
}

// relay copies one connection to the master's socket and back.
// Each direction closes on its own, so an upload goes on after the response
// has ended.
func relay(conn *net.TCPConn, socket string) {
	defer func() { _ = conn.Close() }()
	// Wildcard listeners also accept connections from other machines, which
	// must not reach the remote host's private services.
	if peer, ok := conn.RemoteAddr().(*net.TCPAddr); !ok || !peer.IP.IsLoopback() {
		return
	}
	master, err := net.DialUnix("unix", nil, &net.UnixAddr{Name: socket, Net: "unix"})
	if err != nil {
		log.Printf("! %s: %v", conn.LocalAddr(), err)
		return
	}
	defer func() { _ = master.Close() }()
	uploaded := make(chan struct{})
	go func() {
		_, _ = io.Copy(master, conn)
		_ = master.CloseWrite()
		close(uploaded)
	}()
	_, _ = io.Copy(conn, master)
	_ = conn.CloseWrite()
	<-uploaded
}

type mirror struct {
	session
	skip   map[int]bool
	active map[int]forward
	// warned holds ports already reported as unforwardable, so a port that
	// stays blocked is logged once rather than on every scan.
	warned map[int]bool
}

func (m *mirror) reconcile(want map[int]string) {
	// Close forwards whose remote listener went away or moved
	for port, f := range m.active {
		if want[port] == f.target {
			continue
		}
		m.close(port, f)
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
		f, err := m.open(port, target)
		if err != nil {
			m.warn(port, err.Error())
			continue
		}
		m.active[port] = f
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
			_ = conn.Close()
			return true
		}
	}
	return false
}

// parseListeners reads `ss -Htln` output and maps each port worth mirroring to
// the remote address the relay should connect to.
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
		// Drop the interface suffix before the brackets, as in
		// [fd7a::1]%tailscale0 or 127.0.0.53%lo.
		addr, _, _ := strings.Cut(local[:i], "%")
		addr = strings.Trim(addr, "[]")

		// Prefer 127.0.0.1, then ::1, then whatever specific address the
		// service chose.
		// ss prints a listener for both families as * and one for IPv6 alone
		// as [::], which 127.0.0.1 does not reach.
		var c choice
		switch addr {
		case "*", "0.0.0.0", "127.0.0.1", "::ffff:127.0.0.1":
			c = choice{"127.0.0.1", 0}
		case "::", "::1":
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
