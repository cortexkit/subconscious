package main

import (
	"encoding/json"
	"net/url"
	"strconv"
	"testing"
	"time"
	_ "unsafe" // for go:linkname

	"github.com/nats-io/nats-server/v2/server"
)

// The server's own wait before it asks a stream's source again, after this many failures.
//
//go:linkname sourceRetryWait github.com/nats-io/nats-server/v2/server.calculateRetryBackoff
func sourceRetryWait(fails int) time.Duration

// The longest wait after a request that failed while the link was up.
func TestSourcesAreAskedAgainWithinTenSeconds(t *testing.T) {
	for _, fails := range []int{1, 2, 12, 5000} {
		if wait := sourceRetryWait(fails); wait != 10*time.Second {
			t.Errorf("after %d failures the wait is %v", fails, wait)
		}
	}
}

// The hub's messages arrive as soon as the link is back, also when the link comes back
// while the server still waits for the answer to a request it sent without one.
func TestANewLinkEndsARequestThatWaitsForAnAnswer(t *testing.T) {
	hubDir, hubPort, leafPort, boxPort := t.TempDir(), freeHubPort(t), freeHubPort(t), freeHubPort(t)
	startHub := func() *server.Server {
		return startServer(t, &server.Options{Host: "127.0.0.1", Port: hubPort, JetStream: true, StoreDir: hubDir, JetStreamDomain: "hub",
			LeafNode: server.LeafNodeOpts{Host: "127.0.0.1", Port: leafPort}})
	}
	hub := startHub()
	leafURL, err := url.Parse("nats-leaf://127.0.0.1:" + strconv.Itoa(leafPort))
	if err != nil {
		t.Fatal(err)
	}
	box := startServer(t, &server.Options{Host: "127.0.0.1", Port: boxPort, JetStream: true, StoreDir: t.TempDir(), JetStreamDomain: "box",
		LeafNode: server.LeafNodeOpts{Remotes: []*server.RemoteLeafOpts{{URLs: []*url.URL{leafURL}}}}})
	eventually(t, "no link", func() bool { return box.NumLeafNodes() == 1 })
	atHub := dialBus(t, hubPort)
	atHub.api("$JS.API.STREAM.CREATE.HI", map[string]any{"name": "HI", "subjects": []string{"hi.>"}, "storage": "file"}, nil)
	local := dialBus(t, boxPort)
	local.api("$JS.API.STREAM.CREATE.IN", map[string]any{"name": "IN", "storage": "file", "sources": []any{
		map[string]any{"name": "HI", "external": map[string]any{"api": "$JS.hub.API", "deliver": "deliver.box"}}}}, nil)
	waitFor := func(messages int) time.Duration {
		begun := time.Now()
		for {
			var info struct{ State struct{ Messages int } }
			_, body := local.request("$JS.API.STREAM.INFO.IN", "")
			if err := json.Unmarshal(body, &info); err != nil {
				t.Fatal(err)
			}
			if info.State.Messages >= messages {
				return time.Since(begun)
			}
			if time.Since(begun) > time.Minute {
				t.Fatal("the message never came")
			}
			time.Sleep(50 * time.Millisecond)
		}
	}
	atHub.api("hi.a", "x", nil)
	waitFor(1)

	hub.Shutdown()
	hub.WaitForShutdown()
	// The server notices after 10 seconds, asks again, and waits 30 seconds for the answer.
	time.Sleep(20 * time.Second)
	startHub()
	eventually(t, "no new link", func() bool { return box.NumLeafNodes() == 1 })
	dialBus(t, hubPort).api("hi.a", "x", nil)
	if waited := waitFor(2); waited > 5*time.Second {
		t.Errorf("the message came %v after the link", waited)
	}
}
