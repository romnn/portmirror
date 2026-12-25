package main

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// fakeSSH puts an ssh on the PATH whose scans hang, as they do on a dead
// network, and whose master runs the given shell command.
// It returns a file that exists once a scan has started.
func fakeSSH(t *testing.T, master string) string {
	t.Helper()
	dir := t.TempDir()
	scanning := filepath.Join(dir, "scanning")
	script := `#!/bin/sh
case " $* " in
*" -M "*) ` + master + ` ;;
*" -O check "*) exit 0 ;;
*) touch "` + scanning + `"; exec sleep 30 ;;
esac
`
	if err := os.WriteFile(filepath.Join(dir, "ssh"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	return scanning
}

// waitFor fails the test when the file does not appear in time.
func waitFor(t *testing.T, path string) {
	t.Helper()
	for range 500 {
		if _, err := os.Stat(path); err == nil {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("%s did not appear", path)
}

func startRun(ctx context.Context) <-chan error {
	result := make(chan error, 1)
	go func() { result <- run(ctx, "devbox", nil, time.Second) }()
	return result
}

func TestRunStopsDuringAHangingScan(t *testing.T) {
	// On a dead network the master does not end on SIGTERM either.
	scanning := fakeSSH(t, "trap '' TERM; exec sleep 30")
	ctx, stop := context.WithCancel(t.Context())
	result := startRun(ctx)
	waitFor(t, scanning)

	stop()
	select {
	case <-result:
	case <-time.After(5 * time.Second):
		t.Fatal("run did not return after its context ended")
	}
}

func TestRunEndsWithTheMasterDuringAHangingScan(t *testing.T) {
	dir := t.TempDir()
	drop := filepath.Join(dir, "drop")
	scanning := fakeSSH(t, `while [ ! -e "`+drop+`" ]; do sleep 0.05; done; exit 255`)
	result := startRun(t.Context())
	waitFor(t, scanning)

	if err := os.WriteFile(drop, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-result:
		if err == nil || !strings.Contains(err.Error(), "ssh connection closed") {
			t.Errorf("run returned %v, want the closed ssh connection", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("run did not return after the master ended")
	}
}
