// SPDX-License-Identifier: GPL-2.0-only
package torrentruntime

import (
	"sync/atomic"
	"time"

	"github.com/anacrolix/torrent"
)

const (
	writeRetryDelay    = time.Second
	writeRefusalLimit  = 20 * time.Second
	writeRefusalMemory = 10 * time.Second
	fullDisk           = 1 << 20
)

// writeRefusal is the stretch of time in which the cache's disk took nothing.
type writeRefusal struct{ since, last time.Time }

func (w writeRefusal) again(now time.Time) writeRefusal {
	if w.since.IsZero() || now.Sub(w.last) > writeRefusalMemory {
		w.since = now
	}
	w.last = now
	return w
}

func (w writeRefusal) lasted() time.Duration { return w.last.Sub(w.since) }

func (c *Cache) writeRefused(now time.Time) time.Duration {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.refused = c.refused.again(now)
	return c.refused.lasted()
}

func (c *Cache) refusalReason(otherwise string) string {
	if _, free, err := diskGeometry(c.root); err == nil && free < fullDisk {
		return "disk_full"
	}
	return otherwise
}

// Without a handler the engine stops a torrent's download for good at the first refused write.
func (r *Runtime) retryRefusedWrites(t *torrent.Torrent) {
	var waiting atomic.Bool
	t.SetOnWriteChunkError(func(error) {
		if !waiting.CompareAndSwap(false, true) {
			return
		}
		defer waiting.Store(false)
		if r.cache.writeRefused(time.Now()) >= writeRefusalLimit {
			r.failTorrent(t, r.cache.refusalReason("cache_unavailable"))
			return
		}
		r.ifLive(t, t.DisallowDataDownload)
		select {
		case <-t.Closed():
		case <-time.After(writeRetryDelay):
			r.ifLive(t, t.AllowDataDownload)
		}
	})
}

func (r *Runtime) ifLive(t *torrent.Torrent, act func()) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.refs[t] > 0 {
		act()
	}
}

func (r *Runtime) failTorrent(t *torrent.Torrent, code string) {
	r.mu.Lock()
	var handles []*Handle
	for _, h := range r.handles {
		if h.t == t {
			handles = append(handles, h)
		}
	}
	r.mu.Unlock()
	for _, h := range handles {
		h.fail(code)
	}
}
