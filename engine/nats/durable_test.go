package main

import (
	"fmt"
	"testing"
	"time"

	"github.com/nats-io/nats-server/v2/server"
)

// serveStream starts a server in this process, so that its count of disk syncs can be read,
// and gives it one stream.
func serveStream(t *testing.T, opts *server.Options) *busClient {
	t.Helper()
	opts.Host, opts.Port = "127.0.0.1", freeHubPort(t)
	opts.JetStream, opts.StoreDir, opts.NoSigs = true, t.TempDir(), true
	srv, err := server.NewServer(opts)
	if err != nil {
		t.Fatal(err)
	}
	go srv.Start()
	t.Cleanup(func() {
		srv.Shutdown()
		srv.WaitForShutdown()
	})
	if !srv.ReadyForConnections(20 * time.Second) {
		t.Fatal("the server did not start")
	}
	bus := dialBus(t, opts.Port)
	bus.api("$JS.API.STREAM.CREATE.EV", map[string]any{"name": "EV", "subjects": []string{"ev.>"}, "storage": "file"}, nil)
	return bus
}

func TestAHubConfirmsAMessageOnlyWhenItIsOnTheDisk(t *testing.T) {
	opts := &server.Options{}
	configureHub(opts, &hubListener{Port: uint16(freeHubPort(t))}, nil)
	bus := serveStream(t, &server.Options{SyncAlways: opts.SyncAlways})
	begun := time.Now()
	for n := range 20 {
		before := server.BlockSyncs()
		bus.api("ev.a", fmt.Sprint(n), nil)
		if server.BlockSyncs() == before {
			t.Fatalf("message %d was confirmed before it was on the disk", n)
		}
	}
	t.Logf("20 messages took %s", time.Since(begun))
}

func TestMessagesReachTheDiskWithinASecondAndNotOneByOne(t *testing.T) {
	bus := serveStream(t, &server.Options{})
	for range 2 {
		before := server.BlockSyncs()
		begun := time.Now()
		for n := range 50 {
			bus.api("ev.a", fmt.Sprint(n), nil)
		}
		for server.BlockSyncs() == before {
			if time.Since(begun) > 10*time.Second {
				t.Fatal("the messages were never put on the disk")
			}
			time.Sleep(20 * time.Millisecond)
		}
		// Leave the next round without a pending sync. A slow computer may need several.
		time.Sleep(1500 * time.Millisecond)
		if syncs := server.BlockSyncs() - before; syncs > 25 {
			t.Fatalf("50 messages were put on the disk with %d syncs", syncs)
		}
	}
	idle := server.BlockSyncs()
	time.Sleep(2500 * time.Millisecond)
	if server.BlockSyncs() != idle {
		t.Fatal("an idle server goes on writing to the disk")
	}
}
