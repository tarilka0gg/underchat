// Staying connected, and who gets what the server says.
package main

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"time"
)

var errOffline = errors.New("no connection to Viber")

type waiter struct {
	match func(frame) bool
	got   chan frame
}

// client: a frame goes to the request that waits for it, or else to the
// handler of its kind. Handlers run one after another, in the order things
// came in; one that needs an answer of the server must not wait for it there.
type client struct {
	cred    credentials
	prof    profile
	servers []string
	pauses  []time.Duration
	login   func() (counter int64, bookRevision int)
	cursor  func() int64
	on      map[int]func([]byte) error
	state   func(online bool, err error)

	seq     atomic.Uint32
	mu      sync.Mutex
	cur     *conn
	up      chan struct{} // closed while there is a connection
	waiters map[*waiter]bool
}

func newClient(cred credentials, prof profile) *client {
	c := &client{cred: cred, prof: prof, servers: servers, on: map[int]func([]byte) error{}, up: make(chan struct{}), waiters: map[*waiter]bool{},
		pauses: []time.Duration{time.Second, 2 * time.Second, 5 * time.Second, 15 * time.Second, 30 * time.Second, time.Minute}}
	c.seq.Store(uint32(time.Now().Unix()))
	return c
}

// next numbers a request; its answer repeats the number.
func (c *client) next() uint32 { return c.seq.Add(1) & 0x7fffffff }

func (c *client) online(ctx context.Context) (*conn, error) {
	for {
		c.mu.Lock()
		cur, up := c.cur, c.up
		c.mu.Unlock()
		if cur != nil {
			return cur, nil
		}
		select {
		case <-up:
		case <-ctx.Done():
			return nil, errOffline
		}
	}
}

func (c *client) send(f frame) error {
	c.mu.Lock()
	cur := c.cur
	c.mu.Unlock()
	if cur == nil {
		return errOffline
	}
	if err := cur.send(f); err != nil {
		cur.net.Close() // the reader sees that, and connects anew
		return err
	}
	return nil
}

// ask sends f and waits for the first message that match takes.
func (c *client) ask(ctx context.Context, f frame, match func(frame) bool) (frame, error) {
	w := &waiter{match, make(chan frame, 1)}
	c.mu.Lock()
	c.waiters[w] = true
	cur := c.cur
	c.mu.Unlock()
	defer func() { c.mu.Lock(); delete(c.waiters, w); c.mu.Unlock() }()
	if cur == nil {
		return frame{}, errOffline
	}
	if err := c.send(f); err != nil {
		return frame{}, err
	}
	timer := time.NewTimer(15 * time.Second)
	defer timer.Stop()
	select {
	case got, ok := <-w.got:
		if !ok {
			return frame{}, errOffline
		}
		return got, nil
	case <-timer.C:
		return frame{}, fmt.Errorf("Viber did not answer (%d)", f.kind)
	case <-ctx.Done():
		return frame{}, ctx.Err()
	}
}

func (c *client) answered(f frame) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	for w := range c.waiters {
		if w.match(f) {
			delete(c.waiters, w)
			w.got <- f
			return true
		}
	}
	return false
}

// run stays connected until ctx ends or the phone has unlinked this
// computer; then it says so.
func (c *client) run(ctx context.Context) error {
	for failures := 0; ; failures++ {
		began := time.Now()
		err := c.session(ctx, c.servers[failures%len(c.servers)])
		if ctx.Err() != nil {
			return ctx.Err()
		}
		c.state(false, err)
		if signedOut(err) {
			return err
		}
		if time.Since(began) > time.Minute {
			failures = 0
		}
		select {
		case <-time.After(c.pauses[min(failures, len(c.pauses)-1)]):
		case <-ctx.Done():
			return ctx.Err()
		}
	}
}

func (c *client) session(ctx context.Context, server string) error {
	counter, revision := c.login()
	cn, err := dial(ctx, server, c.cred, c.prof, counter, revision)
	if err != nil {
		return err
	}
	stop := context.AfterFunc(ctx, func() { cn.net.Close() })
	defer stop()
	defer cn.net.Close()

	// what comes in waits here for its handler, so that answers get through
	var q struct {
		sync.Mutex
		all  []frame
		more chan struct{}
	}
	q.more = make(chan struct{}, 1)
	var done sync.WaitGroup
	ended := make(chan struct{})
	done.Go(func() {
		for {
			q.Lock()
			all := q.all
			q.all = nil
			q.Unlock()
			for _, f := range all {
				c.handle(f)
			}
			if len(all) > 0 {
				continue
			}
			select {
			case <-q.more:
			case <-ended:
				return
			}
		}
	})
	defer done.Wait()
	defer close(ended)

	alive := func() error { return cn.send(aliveFrame(0x10, c.cursor(), 1)) }
	if err := alive(); err != nil {
		return err
	}
	quiet := min(max(cn.alive, 30*time.Second), 5*time.Minute)
	done.Go(func() {
		t := time.NewTicker(quiet)
		defer t.Stop()
		for {
			select {
			case <-t.C:
				if alive() != nil {
					cn.net.Close()
				}
			case <-ended:
				return
			}
		}
	})
	defer func() {
		c.mu.Lock()
		c.cur = nil
		c.up = make(chan struct{})
		for w := range c.waiters {
			close(w.got)
		}
		c.waiters = map[*waiter]bool{}
		c.mu.Unlock()
	}()
	first := true
	for {
		// every sign of life is answered, so silence means a dead connection
		_ = cn.net.SetReadDeadline(time.Now().Add(quiet + 30*time.Second))
		f, err := cn.next()
		if err != nil {
			return err
		}
		if first {
			first = false
			c.mu.Lock()
			c.cur = cn
			close(c.up)
			c.mu.Unlock()
			c.state(true, nil)
		}
		if f.kind == msgAlive || c.answered(f) {
			continue
		}
		q.Lock()
		q.all = append(q.all, f)
		q.Unlock()
		select {
		case q.more <- struct{}{}:
		default:
		}
	}
}

func (c *client) handle(f frame) {
	h := c.on[f.kind]
	if h == nil {
		logf("nothing takes message %v", f)
		// some come every minute: said once
		c.on[f.kind] = func([]byte) error { return nil }
		return
	}
	// one unexpected message must not take the rest down with it
	defer func() {
		if r := recover(); r != nil {
			logf("message %v: %v", f, r)
		}
	}()
	if err := h(f.body); err != nil {
		logf("message %v: %v", f, err)
	}
}

// cooldown lets something through once in a while.
type cooldown struct {
	mu   sync.Mutex
	time time.Duration
	last map[any]time.Time
}

func every(d time.Duration) *cooldown { return &cooldown{time: d, last: map[any]time.Time{}} }

func (c *cooldown) try(key any) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	now := time.Now()
	if t, ok := c.last[key]; ok && now.Sub(t) < c.time {
		return false
	}
	if len(c.last) > 1000 {
		for k, t := range c.last {
			if now.Sub(t) >= c.time {
				delete(c.last, k)
			}
		}
	}
	c.last[key] = now
	return true
}
