package main

import (
	"reflect"
	"testing"
)

func TestParseListeners(t *testing.T) {
	// Real `ss -Htln` shapes: IPv4, IPv6, IPv4-mapped, interface-scoped and
	// wildcard addresses, plus the same port bound on several addresses.
	out := `LISTEN 0      4096   127.0.0.53%lo:53         0.0.0.0:*
LISTEN 0      128          0.0.0.0:22         0.0.0.0:*
LISTEN 0      511          0.0.0.0:80         0.0.0.0:*
LISTEN 0      511             [::]:80            [::]:*
LISTEN 0      511        127.0.0.1:5173       0.0.0.0:*
LISTEN 0      4096           [::1]:9229          [::]:*
LISTEN 0      4096               *:8080             *:*
LISTEN 0      4096           [::1]:3000          [::]:*
LISTEN 0      4096       127.0.0.1:3000       0.0.0.0:*
LISTEN 0      4096   100.101.1.2%tailscale0:4443 0.0.0.0:*
LISTEN 0      4096   [fd7a:115c::1]:7000         [::]:*
LISTEN 0      4096   [fd7a:115c::2]%tailscale0:45206 [::]:*
`
	want := map[int]string{
		// Wildcard and IPv4 loopback listeners are reached through 127.0.0.1,
		// which also wins when a port is bound on both loopback families.
		80:   "127.0.0.1",
		3000: "127.0.0.1",
		5173: "127.0.0.1",
		8080: "127.0.0.1",
		// An IPv6-only loopback listener needs the bracketed ::1 target.
		9229: "[::1]",
		// A listener on one specific address is reached at that address.
		4443: "100.101.1.2",
		7000: "[fd7a:115c::1]",
		// The interface suffix is dropped, leaving one pair of brackets.
		45206: "[fd7a:115c::2]",
		// System services on privileged ports, such as sshd on 22 and the DNS
		// stub on 53, are left out.
	}
	if got := parseListeners(out); !reflect.DeepEqual(got, want) {
		t.Errorf("parseListeners:\n got %v\nwant %v", got, want)
	}
}
