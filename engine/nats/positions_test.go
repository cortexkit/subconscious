package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

// busClient speaks just enough of the NATS protocol to send a request and read its answer.
type busClient struct {
	t    *testing.T
	conn net.Conn
	in   *bufio.Reader
	sid  int
}

func dialBus(t *testing.T, port int) *busClient {
	t.Helper()
	return dialBusAs(t, port, "")
}

// dialBusAs signs in with a user whose password is its name.
func dialBusAs(t *testing.T, port int, user string) *busClient {
	t.Helper()
	conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), 5*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	c := &busClient{t: t, conn: conn, in: bufio.NewReader(conn)}
	c.write(fmt.Sprintf("CONNECT {\"verbose\":false,\"pedantic\":false,\"lang\":\"test\",\"version\":\"1\",\"protocol\":1,\"user\":%q,\"pass\":%q}\r\n", user, user))
	return c
}

func (c *busClient) write(text string) {
	c.t.Helper()
	if _, err := io.WriteString(c.conn, text); err != nil {
		c.t.Fatal(err)
	}
}

// request returns the answer and the subject that confirms it, if it has one.
func (c *busClient) request(subject, payload string) (string, []byte) {
	c.t.Helper()
	c.sid++
	inbox := fmt.Sprintf("_INBOX.%d", c.sid)
	c.write(fmt.Sprintf("SUB %s %d\r\nUNSUB %d 1\r\nPUB %s %s %d\r\n%s\r\n", inbox, c.sid, c.sid, subject, inbox, len(payload), payload))
	if err := c.conn.SetReadDeadline(time.Now().Add(20 * time.Second)); err != nil {
		c.t.Fatal(err)
	}
	for {
		line, err := c.in.ReadString('\n')
		if err != nil {
			c.t.Fatalf("no answer from %s: %v", subject, err)
		}
		fields := strings.Fields(line)
		switch {
		case len(fields) == 0:
		case fields[0] == "PING":
			c.write("PONG\r\n")
		case fields[0] == "-ERR":
			c.t.Fatalf("%s: %s", subject, line)
		case fields[0] == "MSG":
			size, err := strconv.Atoi(fields[len(fields)-1])
			if err != nil {
				c.t.Fatal(err)
			}
			body := make([]byte, size+2)
			if _, err := io.ReadFull(c.in, body); err != nil {
				c.t.Fatal(err)
			}
			if fields[2] != strconv.Itoa(c.sid) {
				continue
			}
			confirm := ""
			if len(fields) == 5 {
				confirm = fields[3]
			}
			return confirm, body[:size]
		}
	}
}

// api sends a JetStream request and refuses an error answer.
func (c *busClient) api(subject string, request any, answer any) {
	c.t.Helper()
	payload, err := json.Marshal(request)
	if err != nil {
		c.t.Fatal(err)
	}
	_, body := c.request(subject, string(payload))
	var failed struct {
		Error *struct{ Description string }
	}
	if err := json.Unmarshal(body, &failed); err != nil || failed.Error != nil {
		c.t.Fatalf("%s: %v: %s", subject, err, body)
	}
	if answer != nil {
		if err := json.Unmarshal(body, answer); err != nil {
			c.t.Fatal(err)
		}
	}
}

// next fetches the reader's next message: its number in the stream and the subject that
// confirms it. The number is 0 when none came in the given time.
func (c *busClient) next(wait time.Duration) (int, string) {
	c.t.Helper()
	confirm, _ := c.request("$JS.API.CONSUMER.MSG.NEXT.EV.reader", fmt.Sprintf("{\"batch\":1,\"expires\":%d}", wait.Nanoseconds()))
	if confirm == "" {
		return 0, ""
	}
	// $JS.ACK.<stream>.<reader>.<times delivered>.<number in the stream>. ...
	seq, err := strconv.Atoi(strings.Split(confirm, ".")[5])
	if err != nil {
		c.t.Fatalf("unexpected confirm subject %q", confirm)
	}
	return seq, confirm
}

// readingRig is an engine with one stream of messages and one reader that confirms each.
type readingRig struct {
	t      *testing.T
	engine engineChild
	bus    *busClient
	config string
	port   int
	state  string // the file that holds the reader's position
}

const storedMessages = 2000

func startReading(t *testing.T) *readingRig {
	t.Helper()
	dir := t.TempDir()
	r := &readingRig{t: t, config: filepath.Join(dir, "server.conf"), port: freeHubPort(t)}
	r.state = filepath.Join(dir, "js", "jetstream", "$G", "streams", "EV", "obs", "reader", "o.dat")
	text := fmt.Sprintf("listen: \"127.0.0.1:%d\"\njetstream {store_dir: %q}\n", r.port, filepath.ToSlash(filepath.Join(dir, "js")))
	if err := os.WriteFile(r.config, []byte(text), 0600); err != nil {
		t.Fatal(err)
	}
	r.launch()
	r.bus.api("$JS.API.STREAM.CREATE.EV", map[string]any{"name": "EV", "subjects": []string{"ev.>"}, "storage": "file"}, nil)
	r.bus.api("$JS.API.CONSUMER.CREATE.EV.reader", map[string]any{"stream_name": "EV", "config": map[string]any{
		"durable_name": "reader", "ack_policy": "explicit", "ack_wait": time.Second.Nanoseconds(),
	}}, nil)
	for range storedMessages {
		r.bus.api("ev.a", "x", nil)
	}
	return r
}

func (r *readingRig) launch() {
	r.t.Helper()
	r.engine = launchEngine(r.t, false, r.config)
	r.engine.next(r.t, "ready")
	r.bus = dialBus(r.t, r.port)
}

// read fetches and confirms the next message and returns its number. It takes at least
// 5 ms, so that the stored messages last for the whole test.
func (r *readingRig) read() int {
	r.t.Helper()
	seq, confirm := r.bus.next(5 * time.Second)
	if seq == 0 {
		r.t.Fatal("no message for the reader")
	}
	// With a reply subject, the server answers once it has counted the confirmation.
	r.bus.request(confirm, "+ACK")
	time.Sleep(5 * time.Millisecond)
	return seq
}

// written says when the reader's position was last written.
func (r *readingRig) written() time.Time {
	r.t.Helper()
	info, err := os.Stat(r.state)
	if err != nil {
		r.t.Fatal(err)
	}
	return info.ModTime()
}

func TestPositionsAreWrittenOnceASecondAndAtAStop(t *testing.T) {
	r := startReading(t)
	r.read()
	begun, last, writes, read := time.Now(), r.written(), 0, 1
	for time.Since(begun) < 4*time.Second {
		read = r.read()
		if at := r.written(); !at.Equal(last) {
			last = at
			writes++
		}
	}
	// One write a second, one for each part of a second at the two ends.
	if most := int(time.Since(begun).Seconds()) + 2; writes < 2 || writes > most {
		t.Fatalf("the position was written %d times while %d messages were read, want 2 to %d", writes, read, most)
	}

	// Stop between two writes, so that only the stop can save the last confirmations.
	for before := r.written(); r.written().Equal(before); {
		read = r.read()
	}
	for range 10 {
		read = r.read()
	}
	if err := r.engine.input.Close(); err != nil {
		t.Fatal(err)
	}
	r.engine.wait(t, 0)

	r.launch()
	var info struct {
		AckFloor struct {
			Stream int `json:"stream_seq"`
		} `json:"ack_floor"`
		Unconfirmed int `json:"num_ack_pending"`
	}
	if _, body := r.bus.request("$JS.API.CONSUMER.INFO.EV.reader", ""); json.Unmarshal(body, &info) != nil {
		t.Fatalf("unexpected state of the reader: %s", body)
	}
	if info.AckFloor.Stream != read || info.Unconfirmed != 0 {
		t.Fatalf("after the stop the reader stands at %+v, want %d", info, read)
	}
	if seq := r.read(); seq != read+1 {
		t.Fatalf("after the stop the reader got message %d, want %d", seq, read+1)
	}
}

func TestAKillRepeatsAtMostTheLastSecondAndLosesNothing(t *testing.T) {
	r := startReading(t)
	confirmed := make(map[int]time.Time)
	read := func() {
		seq := r.read()
		confirmed[seq] = time.Now()
	}
	for begun := time.Now(); time.Since(begun) < 1500*time.Millisecond; {
		read()
	}
	// Half a second after a write, so that there is something to repeat.
	for before := r.written(); r.written().Equal(before); {
		read()
	}
	for begun := time.Now(); time.Since(begun) < 500*time.Millisecond; {
		read()
	}
	killed := time.Now()
	if err := r.engine.kill(); err != nil {
		t.Fatal(err)
	}
	<-r.engine.exit

	r.launch()
	got := make(map[int]bool)
	repeated := 0
	for len(got) < storedMessages {
		// Those that the position on disk holds as unconfirmed come after the ack wait.
		seq, confirm := r.bus.next(5 * time.Second)
		if seq == 0 {
			break
		}
		r.bus.request(confirm, "+ACK")
		got[seq] = true
		if at, ok := confirmed[seq]; ok {
			repeated++
			// A second, and half of one for a busy computer.
			if ago := killed.Sub(at); ago > 1500*time.Millisecond {
				t.Errorf("message %d came again, although it was confirmed %v before the kill", seq, ago)
			}
		}
	}
	for seq := 1; seq <= storedMessages; seq++ {
		if _, ok := confirmed[seq]; !ok && !got[seq] {
			t.Errorf("message %d is lost", seq)
		}
	}
	if repeated == 0 {
		t.Error("no message came again, so this test proved nothing")
	}
	t.Logf("%d messages read, %d of them came again after the kill", len(confirmed), repeated)
}
