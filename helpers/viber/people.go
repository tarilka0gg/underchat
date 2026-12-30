// Keys, people and groups: what has to be known before one can talk.
package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync"
	"time"
)

// keys: the account's own.
type keys struct {
	identity keyPair
	fallback preKey
}

var errUnreachable = errors.New("this person has no Viber, or no device that takes encrypted messages")

func (a *app) keyLock(member string) *sync.Mutex {
	a.mu.Lock()
	defer a.mu.Unlock()
	l := a.keyLocks[member]
	if l == nil {
		l = &sync.Mutex{}
		a.keyLocks[member] = l
	}
	return l
}

// refreshKeys begins sessions with new devices of a person, and forgets
// those with devices they have no more.
func (a *app) refreshKeys(ctx context.Context, c *client, k *keys, member string) error {
	l := a.keyLock(member)
	l.Lock()
	defer l.Unlock()
	var known []uint32
	err := a.store.do(func(t *tx) error {
		all, err := t.sessions(member)
		for _, s := range all {
			known = append(known, s.id)
		}
		return err
	})
	if err != nil {
		return err
	}
	f, err := c.ask(ctx, peerKeysQuery(member, known), func(f frame) bool {
		if f.kind != msgPeerKeys {
			return false
		}
		p, err := readPeerKeys(f.body)
		return err == nil && p.member == member
	})
	if err != nil {
		return err
	}
	p, err := readPeerKeys(f.body)
	if err != nil {
		return err
	}
	if p.status != 0 {
		return errUnreachable
	}
	var fresh []peerSession
	var starts []sessionStart
	for _, o := range p.offers {
		s, st, err := initiate(k.identity, p.identity, o)
		if err != nil {
			return err
		}
		fresh, starts = append(fresh, s), append(starts, st)
	}
	began := int64(0)
	if len(starts) > 0 {
		seq := c.next()
		f, err := c.ask(ctx, startFrame(member, seq, k.identity.public, starts), func(f frame) bool {
			r := reader{b: f.body}
			return f.kind == msgSessionsUp && r.u32() == seq && r.err == nil
		})
		if err != nil {
			return err
		}
		r := reader{b: f.body}
		r.u32()
		if status := r.u32(); status != 0 || r.err != nil {
			return fmt.Errorf("Viber refused the keys (%d)", status)
		}
		began = r.i64Or()
	}
	return a.change(func(b *batch) error {
		if err := a.identityOf(b, member, p.identity); err != nil {
			return err
		}
		for _, id := range p.removed {
			if err := b.t.run(`DELETE FROM sessions WHERE member = ? AND id = ?`, member, id); err != nil {
				return err
			}
		}
		for _, s := range fresh {
			if err := b.t.putSession(member, s, began); err != nil {
				return err
			}
		}
		return nil
	})
}

// identityOf notes a person's key; when it is another than before, their
// chat says so.
func (a *app) identityOf(b *batch, member string, key []byte) error {
	var old []byte
	_ = b.t.QueryRow(`SELECT key FROM identities WHERE member = ?`, member).Scan(&old)
	if bytes.Equal(old, key) {
		return nil
	}
	if old != nil {
		if c, ok := b.t.chat(member); ok {
			now := time.Now().UnixMilli()
			m := message{chat: c.id, id: fmt.Sprintf("key-%d", now), sender: member, ts: now, status: "",
				c: content{Kind: "event", Text: "has a new phone or installed Viber anew: their safety number changed"}}
			if err := b.t.putMsg(m); err != nil {
				return err
			}
			b.message(m, "")
		}
	}
	return b.t.run(`INSERT OR REPLACE INTO identities (member, key) VALUES (?, ?)`, member, key)
}

// repairKeys makes sure of a session with all devices of a person, at most
// once a minute. The one that could not read a message begins anew, unless
// it is newer than the message: then both sides have done that already.
func (a *app) repairKeys(c *client, k *keys, member string, session uint32, message int64) {
	if member == "" || !a.repairs.try(member) {
		return
	}
	go func() {
		if message != 0 {
			a.logged("store", a.store.do(func(t *tx) error {
				return t.run(`DELETE FROM sessions WHERE member = ? AND id = ? AND started < ?`, member, session, message)
			}))
		}
		a.logged("keys", a.refreshKeys(a.ctx, c, k, member))
	}()
}

func (a *app) listenKeys(c *client, k *keys) {
	c.on[msgStockRequest] = func(body []byte) error {
		token, n, err := readStockRequest(body)
		if err != nil {
			return err
		}
		fresh := make([]preKey, n)
		for i := range fresh {
			fresh[i] = newPreKey()
		}
		if err := a.store.do(func(t *tx) error { return t.putPreKeys(fresh) }); err != nil {
			return err
		}
		return c.send(stockFrame(token, fresh))
	}
	c.on[msgSession] = func(body []byte) error {
		in, err := readSession(body)
		if err != nil {
			return err
		}
		taken := false
		member := ""
		err = a.change(func(b *batch) error {
			member = b.t.resolve(in.member)
			own, ok := k.fallback, bytes.Equal(in.start.preKey, k.fallback.key.public)
			fresh, err := b.t.isNew(in.token)
			if err != nil {
				return err
			}
			if !fresh {
				taken = true
				return nil
			}
			if !ok {
				if own, ok = b.t.takePreKey(in.start.preKey); !ok {
					// not kept as taken in: the change is undone
					return errDecrypt
				}
			}
			s, err := accept(k.identity, own, in.identity, in.start)
			if err != nil {
				return err
			}
			taken = true
			// in place of the session there was with that device: a peer
			// begins anew when it has lost its keys
			return errors.Join(a.identityOf(b, member, in.identity), b.t.putSession(member, s, in.token))
		})
		if err != nil && !errors.Is(err, errDecrypt) {
			return err
		}
		if err := c.send(sessionAck(in.token, taken)); err != nil {
			return err
		}
		if !taken {
			a.repairKeys(c, k, member, 0, 0)
		}
		return nil
	}
	// of the account's other devices; repeated until confirmed
	c.on[msgSharedIdentity] = func(body []byte) error {
		r := reader{b: body}
		r.skip(20)
		token := r.i64()
		if r.err != nil {
			return r.err
		}
		return c.send(sharedIdentityAck(token))
	}
	c.on[382] = func(body []byte) error {
		r := reader{b: body}
		list32(&r, 43, func() bool { r.str(); r.skip(41); return true })
		token := r.i64()
		if r.err != nil {
			return r.err
		}
		return c.send(tokenAck(347, token))
	}
	c.on[287] = func(body []byte) error {
		r := reader{b: body}
		r.skip(20)
		token, device := r.i64(), r.raw(20)
		if r.err != nil {
			return r.err
		}
		return c.send(newFrame(288, func(w *writer) { w.i64(token).raw(device) }))
	}
}

// People.

// learn keeps what the server says of people in passing, and looks up the
// rest of those who are new. Not to be called within a change.
func (a *app) learn(c *client, all ...person) {
	var wanted []string
	err := a.change(func(b *batch) error {
		for _, p := range all {
			// people it knows nothing of have their number for an id
			if p.member == "" || phoneNumber.MatchString(p.member) {
				continue
			}
			was, _ := b.t.contact(p.member)
			now := was
			if p.name != "" && !phoneNumber.MatchString(p.name) {
				now.name = p.name
			}
			now.photo, now.encrypted = first(p.photo, was.photo), first(p.encrypted, was.encrypted)
			if p.phone != "" {
				now.phone = "+" + strings.TrimPrefix(p.phone, "+")
			}
			if now != was {
				if err := b.t.putContact(now); err != nil {
					return err
				}
				b.renamed(was, now)
			}
			if now.encrypted == "" && a.lookups.try(p.member) {
				wanted = append(wanted, p.member)
			}
		}
		return nil
	})
	if err != nil {
		logf("store: %v", err)
	}
	if len(wanted) > 0 {
		go a.lookUp(c, wanted, true)
	}
}

// renamed: the window has their chat by the old name.
func (b *batch) renamed(was, now contact) {
	if first(was.saved, was.name, was.phone) != first(now.saved, now.name, now.phone) || was.photo != now.photo {
		b.chat(now.member)
	}
	if was.photo != now.photo && now.photo != "" {
		b.say(event{"ev": "avatar", "sender": now.member, "file": b.a.photoOf(b.t, now.member)})
	}
	if now.member == b.a.me && was.name != now.name {
		b.then(b.a.sayReady)
	}
}

// lookUp asks the server who people are, by their ids or their numbers.
func (a *app) lookUp(c *client, ids []string, byMember bool) (found []person, err error) {
	defer func() { a.logged("looking up people", err) }()
	for some := range slices.Chunk(ids, 50) {
		seq := c.next()
		f, err := c.ask(a.ctx, lookupFrame(c.cred.udid, some, byMember, seq), func(f frame) bool {
			if f.kind != msgLookupReply {
				return false
			}
			n, _, _, err := readLookup(f.body)
			return err == nil && n == seq
		})
		if err != nil {
			return found, err
		}
		_, ok, people, err := readLookup(f.body)
		if err == nil && !ok {
			err = errors.New("Viber does not say")
		}
		if err != nil {
			return found, err
		}
		found = append(found, people...)
	}
	// so that learn does not ask for the same ones again
	for _, p := range found {
		a.lookups.try(p.member)
	}
	a.learn(c, found...)
	return found, nil
}

func (a *app) savePeople(all []person) error {
	return a.change(func(b *batch) error {
		for _, p := range all {
			if p.member == "" {
				continue
			}
			was, _ := b.t.contact(p.member)
			now := was
			now.saved, now.photo = p.name, first(p.photo, was.photo)
			if p.phone != "" {
				now.phone = "+" + strings.TrimPrefix(p.phone, "+")
			}
			if err := b.t.putContact(now); err != nil {
				return err
			}
			b.renamed(was, now)
		}
		return nil
	})
}

func (a *app) listenPeople(c *client) {
	c.on[msgPhoneBook] = func(body []byte) error {
		p, err := readPhoneBook(body)
		if err != nil {
			return err
		}
		if err := a.savePeople(p.saved); err != nil {
			return err
		}
		if p.last {
			if err := a.store.do(func(t *tx) error { return t.setCounter("phone book", int64(p.revision)) }); err != nil {
				return err
			}
		}
		return c.send(phoneBookAck(c.cred.udid, p))
	}
	c.on[msgBookUpdate] = func(body []byte) error {
		u, err := readBookUpdate(body)
		if err != nil {
			return err
		}
		have := get(a.store, func(t *tx) int64 { return t.counter("book") })
		if int64(u.revision) > have {
			if err := a.savePeople(u.saved); err != nil {
				return err
			}
			have = int64(u.revision)
			if err := a.store.do(func(t *tx) error { return t.setCounter("book", have) }); err != nil {
				return err
			}
		}
		return c.send(newFrame(281, func(w *writer) { w.raw(c.cred.udid).i64(u.token).u16(0).u32(uint32(have)) }))
	}
}

// Groups.

func (a *app) wantGroupKey(c *client, group int64) {
	if a.keyWanted.try(group) {
		a.logged("the key of a group", c.send(newFrame(392, func(w *writer) { w.i64(group) })))
	}
}

// awaitGroupKey waits until a member has sent the group's key.
func (a *app) awaitGroupKey(ctx context.Context, c *client, group int64) error {
	have := func() bool { return get(a.store, func(t *tx) bool { return t.groupKey(group) != nil }) }
	if have() {
		return nil
	}
	a.wantGroupKey(c, group)
	for range 60 {
		select {
		case <-time.After(500 * time.Millisecond):
		case <-ctx.Done():
			return ctx.Err()
		}
		if have() {
			return nil
		}
	}
	return errors.New("no member has sent this computer the group's key yet: try again when somebody of the group is online")
}

// refreshGroup fetches a group's members and what it is called.
func (a *app) refreshGroup(ctx context.Context, c *client, group int64) (*groupInfo, error) {
	seq := c.next()
	f, err := c.ask(ctx, groupInfoFrame(c.cred.udid, group, seq), func(f frame) bool {
		if f.kind != msgGroupInfo {
			return false
		}
		g, err := readGroupInfo(f.body)
		return err == nil && g.seq == seq
	})
	if err != nil {
		return nil, err
	}
	g, err := readGroupInfo(f.body)
	if err != nil {
		return nil, err
	}
	if g.status > 1 {
		return nil, errors.New("Viber says nothing of this group")
	}
	err = a.change(func(b *batch) error {
		ch := b.t.grouped(group)
		b.chat(ch.id)
		if ch.gone = g.status == 1; ch.gone {
			return b.t.putChat(ch)
		}
		ch.title, ch.icon, ch.community, ch.encrypted, ch.timer = first(g.name, ch.title), g.icon, g.community, g.encrypted, g.timer
		return errors.Join(b.t.putChat(ch), b.t.run(`DELETE FROM members WHERE chat = ?`, ch.id), b.t.putMembers(ch.id, append(g.members, groupMember{id: a.me})))
	})
	if err != nil {
		return nil, err
	}
	a.learn(c, a.peopleOf(g.members)...)
	return g, nil
}

func (a *app) peopleOf(all []groupMember) []person {
	return get(a.store, func(t *tx) (out []person) {
		for _, m := range all {
			out = append(out, person{member: t.resolve(m.id), name: m.name, photo: m.photo})
		}
		return out
	})
}

// learnGroup fetches the members of a group only heard of so far.
func (a *app) learnGroup(c *client, group int64) {
	known := get(a.store, func(t *tx) bool { all, _ := t.members(groupID(group)); return len(all) > 0 })
	if !known && a.groupLookups.try(group) {
		go func() { _, err := a.refreshGroup(a.ctx, c, group); a.logged("a group", err) }()
	}
}

func (a *app) listenGroups(c *client, k *keys) {
	c.on[msgGroups] = func(body []byte) error {
		last, people, groups, err := readGroups(body)
		if err != nil {
			return err
		}
		a.learn(c, people...)
		var wanted []int64
		err = a.change(func(b *batch) error {
			for _, g := range groups {
				ch := b.t.grouped(g.id)
				ch.title, ch.icon, ch.encrypted = first(g.name, ch.title), first(g.icon, ch.icon), g.encrypted
				if err := errors.Join(b.t.putChat(ch), b.t.putMembers(ch.id, g.members)); err != nil {
					return err
				}
				b.chat(ch.id)
				if g.encrypted && b.t.groupKey(g.id) == nil {
					wanted = append(wanted, g.id)
				}
			}
			if last {
				return b.t.setMeta("recovered", "1")
			}
			return nil
		})
		for _, g := range wanted {
			a.wantGroupKey(c, g)
		}
		return err
	}
	c.on[msgGroupChange] = func(body []byte) error {
		g, err := readGroupChange(body)
		if err != nil {
			return err
		}
		actor := get(a.store, func(t *tx) string { return t.resolve(g.actor) })
		people := a.peopleOf(g.members)
		understood := true
		err = a.change(func(b *batch) error {
			fresh, err := b.t.isNew(g.token)
			if err != nil || !fresh {
				return err
			}
			return a.groupChanged(b, g, actor)
		})
		if unreadable(err) {
			// an old key that comes late does no harm; if the one here is
			// outdated, the next message will tell
			logf("a group: %v", err)
			understood = false
			if get(a.store, func(t *tx) bool { return t.groupKey(g.group) == nil }) {
				a.wantGroupKey(c, g.group)
			}
			session := uint32(0)
			if g.secret != nil {
				session = g.secret.session
			}
			a.repairKeys(c, k, actor, session, g.token)
			go func() { _, err := a.refreshGroup(a.ctx, c, g.group); a.logged("a group", err) }()
		} else if err != nil {
			return err
		}
		if err := c.send(groupChangeAck(g, understood)); err != nil {
			return err
		}
		if g.kind == groupKeyWanted && g.forUs && actor != a.me && a.keyGiven.try(fmt.Sprint(g.group, actor)) {
			go func() { a.logged("a group's key", a.giveGroupKey(c, k, g.group, actor)) }()
		}
		a.learn(c, people...)
		a.learnGroup(c, g.group)
		return nil
	}
}

// groupChanged: somebody changed a group, or sent its key.
func (a *app) groupChanged(b *batch, g *groupChange, actor string) error {
	name := ""
	if g.secret != nil {
		s, ok := b.t.session(actor, g.secret.session)
		if !ok {
			return fmt.Errorf("%w: no session with who sent a group's key", errDecrypt)
		}
		s, key, n, err := g.secret.open(s)
		if err != nil {
			return err
		}
		if err := errors.Join(b.t.moveSessions(actor, s), b.t.addGroupKey(g.group, key)); err != nil {
			return err
		}
		name = n
	}
	if g.newName != nil {
		key := b.t.groupKey(g.group)
		if key == nil {
			return fmt.Errorf("%w: no key for the group's name", errDecrypt)
		}
		key, n, err := g.newName.open(key)
		if err != nil {
			return err
		}
		if err := b.t.putGroupKey(g.group, key); err != nil {
			return err
		}
		name = first(n, name)
	}
	c := b.t.grouped(g.group)
	if at := g.attributes; at != nil {
		name = first(name, at.name)
		c.community = at.community
		if at.iconChanged {
			c.icon = at.icon
		}
	}
	name = first(name, g.name)
	c.title = first(name, c.title)
	c.encrypted = c.encrypted || g.secret != nil || g.newName != nil
	leaving := g.kind == groupLeft || g.kind == groupRemoved
	var who []string
	for _, m := range g.members {
		id := b.t.resolve(m.id)
		who = append(who, a.name(b.t, id))
		if id == a.me {
			c.gone = leaving
		}
		// asking for the key must make nobody a member: only they get it
		var err error
		if leaving {
			err = b.t.run(`DELETE FROM members WHERE chat = ? AND member = ?`, c.id, id)
		} else if g.kind != groupKeyWanted {
			err = b.t.putMembers(c.id, []groupMember{m})
		}
		if err != nil {
			return err
		}
	}
	all := strings.Join(who, ", ")
	text := ""
	switch g.kind {
	case groupRenamed:
		text = "renamed the group to " + name
	case groupAttrs:
		if g.newName != nil || g.attributes != nil && g.attributes.nameChanged {
			text = "renamed the group to " + name
		} else if g.attributes != nil && g.attributes.iconChanged {
			text = "changed the group's picture"
		}
	case groupAdded, groupAdded2:
		text = "added " + all
	case groupLeft:
		text = "left the group"
		if len(g.members) == 1 {
			actor = b.t.resolve(g.members[0].id)
		}
	case groupRemoved:
		text = "removed " + all
	case groupRole:
		text = "changed what " + all + " may do"
	}
	if text == "" {
		b.chat(c.id)
		return b.t.putChat(c)
	}
	return a.insert(b, c, content{Kind: "event", Text: text}, origin{token: g.token, sender: a.self(actor), at: g.at})
}

// giveGroupKey sends a group's key to a member who has lost it, which the
// server chose this computer for. The server alone must not decide who can
// read a group, so only those known as members here get it.
func (a *app) giveGroupKey(c *client, k *keys, group int64, member string) error {
	in := get(a.store, func(t *tx) bool {
		all, _ := t.members(groupID(group))
		return t.groupKey(group) != nil && slices.ContainsFunc(all, func(m groupMember) bool { return m.id == member })
	})
	if !in {
		return errors.New("not given: no key here, or they are no member")
	}
	// keys are mostly lost with a change of the phone
	if err := a.refreshKeys(a.ctx, c, k, member); err != nil {
		return err
	}
	var f frame
	err := a.store.do(func(t *tx) error {
		all, err := t.sessions(member)
		if err != nil {
			return err
		}
		if len(all) == 0 {
			return errUnreachable
		}
		ch, _ := t.chat(groupID(group))
		key := t.groupKey(group)
		s, heads, moved, err := sealSecret(key, ch.title, map[string][]peerSession{member: all})
		if err != nil {
			return err
		}
		f = restoreFrame(group, c.next(), key, s, member, heads[member])
		return errors.Join(f.check(), t.moveSessions(member, moved[member]...))
	})
	if err != nil {
		return err
	}
	return c.send(f)
}
