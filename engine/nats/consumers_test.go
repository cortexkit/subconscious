package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// A permission sees a reader's name only in the subject. So a request on the subject
// without a name mustn't make or change a named reader through its body.
func TestAReadersNameCountsOnlyInTheSubject(t *testing.T) {
	dir := t.TempDir()
	port := freeHubPort(t)
	config := filepath.Join(dir, "server.conf")
	text := fmt.Sprintf(`listen: "127.0.0.1:%d"
jetstream {store_dir: %q}
no_auth_user: box
accounts: { FLEET: { jetstream: enabled, users: [
  {user: owner, password: owner}
  {user: box, password: box, permissions: {
    publish: ["$JS.API.CONSUMER.CREATE.EV"], subscribe: ["_INBOX.>"]}}
] } }
`, port, filepath.ToSlash(filepath.Join(dir, "js")))
	if err := os.WriteFile(config, []byte(text), 0600); err != nil {
		t.Fatal(err)
	}
	engine := launchEngine(t, false, config)
	engine.next(t, "ready")
	owner := dialBusAs(t, port, "owner")
	owner.api("$JS.API.STREAM.CREATE.EV", map[string]any{"name": "EV", "subjects": []string{"ev.>"}}, nil)
	type reader struct {
		Config struct {
			InactiveThreshold int64 `json:"inactive_threshold"`
		}
	}
	var before, after reader
	owner.api("$JS.API.CONSUMER.CREATE.EV.rooms_other", map[string]any{"stream_name": "EV", "config": map[string]any{
		"name": "rooms_other", "ack_policy": "explicit"}}, &before)

	box := dialBusAs(t, port, "box")
	create := func(config map[string]any) string {
		payload, err := json.Marshal(map[string]any{"stream_name": "EV", "config": config})
		if err != nil {
			t.Fatal(err)
		}
		_, body := box.request("$JS.API.CONSUMER.CREATE.EV", string(payload))
		return string(body)
	}
	const refused = "the name of a consumer must be in the subject"
	for _, name := range []string{"rooms_other", "rooms_new", "JS_SRC_abc", "JS_MIRROR_abc"} {
		// "ack_policy" is the same, so without the rule this lets the other's reader end after a second.
		body := create(map[string]any{"name": name, "ack_policy": "explicit", "inactive_threshold": 1_000_000_000})
		if !strings.Contains(body, refused) {
			t.Errorf("a request with the name %s in its body was answered with %s", name, body)
		}
	}
	var made struct {
		Name  string
		Error any
	}
	if err := json.Unmarshal([]byte(create(map[string]any{"ack_policy": "explicit"})), &made); err != nil {
		t.Fatal(err)
	}
	if made.Error != nil || made.Name == "" || made.Name == "rooms_other" {
		t.Errorf("a reader without a name: %+v", made)
	}
	// A stream that takes in another one without a filter asks for its reader like
	// this. It never gets the reader that already has the name.
	made.Name = ""
	body := create(map[string]any{"name": "rooms_other", "ack_policy": "none", "direct": true, "sourcing": true,
		"deliver_subject": "_INBOX.source", "flow_control": true, "idle_heartbeat": 5_000_000_000, "max_deliver": 1,
		"ack_wait": 79_200_000_000_000, "inactive_threshold": 10_000_000_000})
	if err := json.Unmarshal([]byte(body), &made); err != nil {
		t.Fatal(err)
	}
	if made.Error != nil || !strings.HasPrefix(made.Name, "rooms_other-") {
		t.Errorf("a stream's reader of its source: %s", body)
	}
	owner.api("$JS.API.CONSUMER.INFO.EV.rooms_other", map[string]any{}, &after)
	if before.Config.InactiveThreshold == 0 || after != before {
		t.Errorf("the other's reader was %+v and is %+v", before, after)
	}
}
