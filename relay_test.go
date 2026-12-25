package main

import (
	"io"
	"net"
	"path/filepath"
	"testing"
	"time"
)

// A server that has finished its response may still read the rest of the
// upload, as one that answers early does.
func TestRelayPassesTheUploadOnAfterTheResponseEnded(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "8080")
	remote, err := net.ListenUnix("unix", &net.UnixAddr{Name: socket, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = remote.Close() }()
	local, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = local.Close() }()
	go serve(local, socket)

	// The server answers and closes its half, then reads to the end.
	uploads := make(chan string, 1)
	go func() {
		conn, err := remote.AcceptUnix()
		if err != nil {
			return
		}
		defer func() { _ = conn.Close() }()
		_, _ = conn.Write([]byte("response"))
		_ = conn.CloseWrite()
		upload, _ := io.ReadAll(conn)
		uploads <- string(upload)
	}()

	conn, err := net.Dial("tcp", local.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = conn.Close() }()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))

	// The response ends while the upload is still open.
	response, err := io.ReadAll(conn)
	if err != nil || string(response) != "response" {
		t.Fatalf("read %q, %v", response, err)
	}
	if _, err := conn.Write([]byte("upload")); err != nil {
		t.Fatal(err)
	}
	_ = conn.(*net.TCPConn).CloseWrite()

	select {
	case upload := <-uploads:
		if upload != "upload" {
			t.Errorf("the server read %q", upload)
		}
	case <-time.After(5 * time.Second):
		t.Error("the upload did not end")
	}
}
