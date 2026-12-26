package main

import (
	"crypto/tls"
	"io"
	"net"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	"github.com/nats-io/nats-server/v2/server"
)

func TestSleepShowsOnTheWallClock(t *testing.T) {
	last := time.Now().UnixMilli()
	for _, tc := range []struct {
		gap  time.Duration
		want bool
	}{{time.Second, false}, {wakeGap, false}, {wakeGap + time.Second, true}, {8 * time.Hour, true}, {-time.Hour, false}} {
		if got := slept(last, last+tc.gap.Milliseconds()); got != tc.want {
			t.Errorf("%v between two looks: slept %v, want %v", tc.gap, got, tc.want)
		}
	}
}

// strandingRelay stands between a link and its hub. Connections made before the last
// strand() go silent without being closed, as after a sleep.
type strandingRelay struct {
	net.Listener
	hub      string
	accepted atomic.Int64
	stranded atomic.Int64
}

func (r *strandingRelay) strand() { r.stranded.Store(r.accepted.Load()) }

func (r *strandingRelay) run() {
	for {
		from, err := r.Accept()
		if err != nil {
			return
		}
		number := r.accepted.Add(1)
		to, err := net.Dial("tcp", r.hub)
		if err != nil {
			_ = from.Close()
			continue
		}
		pass := func(to, from net.Conn) {
			defer to.Close()
			buffer := make([]byte, 32<<10)
			for {
				n, err := from.Read(buffer)
				if number > r.stranded.Load() {
					if _, writeErr := to.Write(buffer[:n]); writeErr != nil {
						return
					}
				} else if err != nil {
					// The end of a stranded connection reaches nobody either.
					_, _ = io.Copy(io.Discard, to)
					return
				}
				if err != nil {
					return
				}
			}
		}
		go pass(to, from)
		go pass(from, to)
	}
}

func TestALinkIsMadeAnewOnceAfterASleep(t *testing.T) {
	cert, leafCert, _ := certificate(t, nil, nil, false)
	port := freeHubPort(t)
	opts := &server.Options{Host: "127.0.0.1", Port: -1, LeafNode: server.LeafNodeOpts{NoAdvertise: true}}
	configureHub(opts, &hubListener{Port: uint16(port)}, &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13})
	startServer(t, opts)
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	relay := &strandingRelay{Listener: listener, hub: net.JoinHostPort("127.0.0.1", strconv.Itoa(port))}
	go relay.run()

	var sleep atomic.Int64
	r := startStatus(t, func() time.Time { return time.Now().Add(time.Duration(sleep.Load())) })
	link := sampleRemote(certPin(leafCert))
	link.URLs = []string{"tls://" + listener.Addr().String()}
	generation := uint64(1)
	r.states <- message{Type: "state", Generation: &generation, Remotes: []remote{link}}
	r.next("status", linked(true))

	settled := func(when string, want int64) {
		t.Helper()
		time.Sleep(2500 * time.Millisecond)
		if got := relay.accepted.Load(); got != want {
			t.Fatalf("%s: %d connections, want %d", when, got, want)
		}
	}
	relay.strand()
	settled("a silent link without a sleep", 1)

	sleep.Store(int64(time.Hour))
	deadline := time.Now().Add(20 * time.Second)
	for relay.accepted.Load() < 2 {
		if time.Now().After(deadline) {
			t.Fatal("the link wasn't made anew after the sleep")
		}
		time.Sleep(10 * time.Millisecond)
	}
	settled("after the sleep", 2)
	if r.srv.NumLeafNodes() != 1 {
		t.Fatal("the new link didn't come up")
	}
}
