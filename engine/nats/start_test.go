package main

import (
	"errors"
	"testing"
	"testing/synctest"
	"time"
)

// slowStart is a server that is ready at a set time and until then reads one block of
// messages every so often.
type slowStart struct {
	begun, reads time.Duration
	every        time.Duration
	start        time.Time
}

func (s *slowStart) ready(wait time.Duration) bool {
	if left := s.begun - time.Since(s.start); left <= wait {
		time.Sleep(max(0, left))
		return true
	}
	time.Sleep(wait)
	return false
}

func (s *slowStart) blocks() uint64 { return uint64(min(time.Since(s.start), s.reads) / s.every) }

func TestAStartGoesOnAsLongAsMessagesAreRead(t *testing.T) {
	const never = 1000 * time.Hour
	for _, tc := range []struct {
		name         string
		begun, reads time.Duration
		every        time.Duration
		ready        bool
		took         time.Duration
	}{
		{"an empty store", 30 * time.Millisecond, 0, time.Second, true, 30 * time.Millisecond},
		{"half an hour of reading", 30 * time.Minute, 30 * time.Minute, 20 * time.Second, true, 30 * time.Minute},
		{"a disk that hangs after two minutes", never, 2 * time.Minute, time.Second, false, 3 * time.Minute},
		{"a server that never reads", never, 0, time.Second, false, time.Minute},
	} {
		t.Run(tc.name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				s := &slowStart{tc.begun, tc.reads, tc.every, time.Now()}
				var reports []uint64
				ready, err := waitReady(s.ready, s.blocks, func(n uint64) error { reports = append(reports, n); return nil })
				if took := time.Since(s.start); ready != tc.ready || err != nil || took < tc.took || took > tc.took+2*time.Second {
					t.Fatalf("ready %v after %v (%v), want %v after %v", ready, took, err, tc.ready, tc.took)
				}
				if want := int(tc.took / time.Second); len(reports) < want-2 || len(reports) > want+2 {
					t.Fatalf("%d reports in %v, want one a second", len(reports), tc.took)
				}
			})
		})
	}
	synctest.Test(t, func(t *testing.T) {
		s := &slowStart{never, never, time.Second, time.Now()}
		gone := errors.New("the wrapper is gone")
		if ready, err := waitReady(s.ready, s.blocks, func(uint64) error { return gone }); ready || err != gone {
			t.Fatalf("got %v, %v", ready, err)
		}
	})
}
