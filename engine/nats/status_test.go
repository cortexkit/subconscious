package main

import (
	"bufio"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"github.com/nats-io/nats-server/v2/server"
)

// A change shows within a second; the rest is for a busy computer.
const statusLimit = 1500 * time.Millisecond

type timedFrame struct {
	at    time.Time
	frame map[string]any
}

// statusRig runs serve beside a server that has no hub yet, and signs for its link.
type statusRig struct {
	t       *testing.T
	srv     *server.Server
	tracker *remoteTracker
	states  chan message
	frames  chan timedFrame
}

func startStatus(t *testing.T, now func() time.Time) *statusRig {
	t.Helper()
	config := filepath.Join(t.TempDir(), "server.conf")
	if err := os.WriteFile(config, []byte("listen: \"127.0.0.1:-1\"\n"), 0600); err != nil {
		t.Fatal(err)
	}
	opts, err := loadOptions(config)
	if err != nil {
		t.Fatal(err)
	}
	_, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	reader, writer := io.Pipe()
	r := &statusRig{t: t, srv: startServer(t, opts), tracker: newRemoteTracker(), states: make(chan message), frames: make(chan timedFrame, 1000)}
	r.tracker.now = now
	out := &output{w: writer}
	sign := newSigner(out, r.tracker.failed)
	done := make(chan struct{})
	served := make(chan error, 1)
	go func() {
		for lines := bufio.NewScanner(reader); lines.Scan(); {
			at := time.Now()
			var frame map[string]any
			if json.Unmarshal(lines.Bytes(), &frame) != nil {
				continue
			}
			if frame["type"] == "sign" {
				id := uint64(frame["id"].(float64))
				nonce := []byte(frame["nonce_b64"].(string))
				sign.reply(message{Type: "sign_ok", ID: &id, JWT: "test", SignatureB64: base64.RawURLEncoding.EncodeToString(ed25519.Sign(key, nonce))})
				continue
			}
			r.frames <- timedFrame{at, frame}
		}
	}()
	go func() {
		served <- serve(config, r.srv, false, nil, nil, r.states, out, sign, r.tracker, done)
	}()
	t.Cleanup(func() {
		close(done)
		close(sign.done)
		if err := <-served; err != nil {
			t.Error(err)
		}
		_ = writer.Close()
	})
	return r
}

// next returns the next frame of this kind for which wanted holds.
func (r *statusRig) next(kind string, wanted func(map[string]any) bool) timedFrame {
	r.t.Helper()
	deadline := time.After(10 * time.Second)
	for {
		select {
		case f := <-r.frames:
			if f.frame["type"] == kind && wanted(f.frame) {
				return f
			}
		case <-deadline:
			r.t.Fatalf("no such %s frame", kind)
		}
	}
}

func linked(want bool) func(map[string]any) bool {
	return func(frame map[string]any) bool {
		leafs := frame["leafs"].([]any)
		return len(leafs) == 1 && (leafs[0].(map[string]any)["state"] == "connected") == want
	}
}

func TestStatusShowsALostAndANewLinkWithinASecond(t *testing.T) {
	cert, leafCert, _ := certificate(t, nil, nil, false)
	port := freeHubPort(t)
	startHub := func() *server.Server {
		opts := &server.Options{Host: "127.0.0.1", Port: -1, LeafNode: server.LeafNodeOpts{NoAdvertise: true}}
		configureHub(opts, &hubListener{Port: uint16(port)}, &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13})
		return startServer(t, opts)
	}
	r := startStatus(t, time.Now)
	// The first status comes at once.
	r.next("status", func(frame map[string]any) bool { return len(frame["leafs"].([]any)) == 0 })

	shows := func(what string, want bool) {
		t.Helper()
		links := map[bool]int{true: 1, false: 0}[want]
		eventually(t, what+" didn't happen", func() bool { return r.srv.NumLeafNodes() == links })
		happened := time.Now()
		if late := r.next("status", linked(want)).at.Sub(happened); late > statusLimit {
			t.Fatalf("%s showed %v later", what, late)
		}
	}

	link := sampleRemote(certPin(leafCert))
	link.URLs = []string{"tls://127.0.0.1:" + strconv.Itoa(port)}
	generation := uint64(1)
	r.states <- message{Type: "state", Generation: &generation, Remotes: []remote{link}}
	applied := r.next("applied", func(map[string]any) bool { return true })
	// No hub answers yet. The status after a changed setting doesn't wait for the next look.
	if late := r.next("status", linked(false)).at.Sub(applied.at); late > 500*time.Millisecond {
		t.Fatalf("the status after a changed setting came %v later", late)
	}

	hub := startHub()
	shows("the first link", true)
	hub.Shutdown()
	hub.WaitForShutdown()
	shows("the lost link", false)
	startHub()
	shows("the new link", true)

	// Each look at a connected link clears its last error, so this counts the looks.
	looks, begun := 0, time.Now()
	for time.Since(begun) < 3*time.Second {
		r.tracker.failed(link.Name, errors.New("counted"))
		for cleared := false; !cleared && time.Since(begun) < 3*time.Second; {
			time.Sleep(5 * time.Millisecond)
			r.tracker.mu.Lock()
			cleared = r.tracker.errors[link.Name] == ""
			r.tracker.mu.Unlock()
			if cleared {
				looks++
			}
		}
	}
	if most := int(time.Since(begun).Seconds()) + 1; looks < 2 || looks > most {
		t.Fatalf("looked at the status %d times in %v, want 2 to %d", looks, time.Since(begun), most)
	}
}
