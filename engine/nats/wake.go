package main

import (
	"log"
	"time"

	"github.com/nats-io/nats-server/v2/server"
)

// How far apart two looks at the status have to be for the computer to have slept
// between them. They come a second apart, and a busy computer delays them far less.
const wakeGap = 30 * time.Second

// slept takes milliseconds of the wall clock. Subtracting two times of Go would use a
// clock that stands still while macOS or Linux sleeps. Setting the clock forward looks
// the same as a sleep, and then the links are only made anew once, within about two
// seconds.
func slept(lastMS, nowMS int64) bool {
	return nowMS-lastMS > wakeGap.Milliseconds()
}

// redial makes the links to hubs anew. During a sleep the other side or a router on
// the way can have given a link up, and this side doesn't hear of it: NATS would call
// it connected until two of its pings went unanswered, which takes up to six minutes.
// NATS dials a closed link again after a second. Links that other computers made to
// this one are theirs to dial again.
func redial(srv *server.Server) {
	leafz, err := srv.Leafz(nil)
	if err != nil {
		return
	}
	for _, leaf := range leafz.Leafs {
		if leaf.IsSpoke && srv.DisconnectClientByID(leaf.ID) == nil {
			log.Print("the computer slept, so a link to a hub is made anew")
		}
	}
}
