package main

import (
	"log"
	"time"
)

// How long a start may go on without a sign of progress. A sign is a block of stored
// messages (at most 8 MB) that was read, so this is far more than a slow disk needs.
const stalledStart = time.Minute

// waitReady waits until the server is ready. After an unclean end NATS reads every stored
// message again before it opens its port, which takes minutes with a large store on a slow
// computer, so there is no limit as long as it goes on reading. report tells the wrapper
// once a second how many blocks have been read. The answer is false when nothing has
// happened for too long.
func waitReady(ready func(time.Duration) bool, blocksRead func() uint64, report func(uint64) error) (bool, error) {
	read, since := blocksRead(), time.Now()
	logged := false
	for !ready(time.Second) {
		if now := blocksRead(); now != read {
			read, since = now, time.Now()
		} else if time.Since(since) >= stalledStart {
			return false, nil
		}
		if !logged && read > 0 {
			log.Print("NATS checks its stored messages before it starts; this can take a few minutes")
			logged = true
		}
		if err := report(read); err != nil {
			return false, err
		}
	}
	return true, nil
}
