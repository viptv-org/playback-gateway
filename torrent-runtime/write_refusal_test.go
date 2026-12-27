// SPDX-License-Identifier: GPL-2.0-only
package torrentruntime

import (
	"bytes"
	"io"
	"net/http"
	"os"
	"testing"
	"time"
)

func TestRefusedWritesAreOneStretchUntilTheyPause(t *testing.T) {
	start := time.Unix(1000, 0)
	at := func(seconds int) time.Time { return start.Add(time.Duration(seconds) * time.Second) }
	refusal := writeRefusal{}.again(at(0))
	if refusal.lasted() != 0 {
		t.Fatalf("the first refusal already lasted %v", refusal.lasted())
	}
	for _, second := range []int{2, 9, 19} {
		refusal = refusal.again(at(second))
		if refusal.lasted() != time.Duration(second)*time.Second {
			t.Fatalf("after %d s the stretch is %v", second, refusal.lasted())
		}
	}
	if refusal = refusal.again(at(30)); refusal.lasted() != 0 {
		t.Fatalf("a refusal long after the last one continues its stretch: %v", refusal.lasted())
	}
}

type refusingCache struct {
	t       *testing.T
	runtime *Runtime
	root    string
}

func newRefusingCache(t *testing.T) refusingCache {
	t.Helper()
	if os.Geteuid() == 0 {
		t.Skip("root may write into a directory without write permission")
	}
	root := t.TempDir()
	r, err := newRuntime(Config{CacheDir: root, CacheBytes: 4 << 20}, true)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { r.Close() })
	return refusingCache{t, r, root}
}

func (c refusingCache) refuse(refused bool) {
	c.t.Helper()
	mode := os.FileMode(0700)
	if refused {
		mode = 0500
	}
	if err := os.Chmod(c.root, mode); err != nil {
		c.t.Fatal(err)
	}
}

func (c refusingCache) refusal() writeRefusal {
	c.runtime.cache.mu.Lock()
	defer c.runtime.cache.mu.Unlock()
	return c.runtime.cache.refused
}

func (c refusingCache) await(what string, holds func() bool) {
	c.t.Helper()
	for deadline := time.Now().Add(15 * time.Second); !holds(); time.Sleep(10 * time.Millisecond) {
		if time.Now().After(deadline) {
			c.t.Fatal("deadline: " + what)
		}
	}
}

func TestDownloadGoesOnOnceTheDiskTakesDataAgain(t *testing.T) {
	seed, raw, data := seedFixture(t, false)
	cache := newRefusingCache(t)
	h := readyHandle(t, cache.runtime, raw)
	defer h.Close()
	cache.refuse(true)
	defer cache.refuse(false)
	got := make(chan []byte, 1)
	go func() { got <- fetchRange(t, h, 0, 65535) }()
	connectSeed(h, seed)
	cache.await("several refused writes", func() bool { return cache.refusal().lasted() > writeRetryDelay })
	cache.refuse(false)
	select {
	case b := <-got:
		if !bytes.Equal(b, data[:65536]) {
			t.Fatal("wrong bytes after the refused writes")
		}
	case <-time.After(10 * time.Second):
		t.Fatal("the download stayed stopped")
	}
	if refusal := cache.refusal(); !refusal.since.IsZero() {
		t.Fatalf("a write that was taken left the refusal standing: %+v", refusal)
	}
	if p := h.Observe(); p.Error != "" || !p.Ready {
		t.Fatalf("the input failed: %+v", p)
	}
}

func TestInputFailsWhileTheDiskKeepsRefusingAndTheNextOnePlays(t *testing.T) {
	seed, raw, data := seedFixture(t, false)
	cache := newRefusingCache(t)
	h := readyHandle(t, cache.runtime, raw)
	cache.refuse(true)
	defer cache.refuse(false)
	now := time.Now()
	cache.runtime.cache.mu.Lock()
	cache.runtime.cache.refused = writeRefusal{since: now.Add(-writeRefusalLimit), last: now}
	cache.runtime.cache.mu.Unlock()
	connectSeed(h, seed)
	reader := make(chan struct{})
	go func() {
		defer close(reader)
		if response, err := http.Get(h.MediaURL()); err == nil {
			io.Copy(io.Discard, response.Body)
			response.Body.Close()
		}
	}()
	cache.await("the input fails", func() bool { return h.Observe().Error != "" })
	if p := h.Observe(); p.Error != "cache_unavailable" || p.Ready {
		t.Fatalf("unexpected end: %+v", p)
	}
	cache.await("its reader ends", func() bool {
		select {
		case <-reader:
			return true
		default:
			return false
		}
	})
	cache.refuse(false)
	next := readyHandle(t, cache.runtime, raw)
	defer next.Close()
	connectSeed(next, seed)
	if !bytes.Equal(fetchRange(t, next, 0, 65535), data[:65536]) {
		t.Fatal("wrong bytes from the next input")
	}
}
