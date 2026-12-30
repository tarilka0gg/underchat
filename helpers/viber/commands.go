// What the window asks for.
package main

import (
	"context"
	"crypto/sha1"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
)

func ctx30() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), 30*time.Second)
}

func (a *app) cmdHistory(c command) {
	if c.Limit <= 0 {
		c.Limit = 50
	}
	var out []event
	err := a.store.do(func(t *tx) error {
		var all []message
		var err error
		switch {
		case c.Around != "":
			m, ok := t.msg(c.Chat, c.Around)
			if !ok {
				return errors.New("no such message")
			}
			before, e1 := t.history(c.Chat, c.Around, c.Limit/2)
			after, e2 := t.after(c.Chat, c.Around, c.Limit/2)
			all, err = append(append(before, m), after...), errors.Join(e1, e2)
		case c.After != "":
			all, err = t.after(c.Chat, c.After, c.Limit)
		default:
			all, err = t.history(c.Chat, c.Before, c.Limit)
		}
		for _, m := range all {
			out = append(out, answer(c.ID, a.messageEvent(t, m)))
		}
		return err
	})
	if err != nil {
		emitErr(c.ID, "history: %v", err)
		return
	}
	for _, ev := range out {
		emit(ev)
	}
	done := event{"ev": "history_done", "chat": c.Chat}
	if len(out) < c.Limit && c.Around == "" && c.After == "" {
		done["note"] = "older messages may be only on the phone: to get them press a, and h on the Viber account"
	}
	emit(answer(c.ID, done))
	if c.ID == "" && c.Before == "" {
		a.askPresence(c.Chat)
	}
}

// askPresence: when a chat is opened, whether the person is online.
func (a *app) askPresence(chat string) {
	cl := a.client()
	if cl == nil || strings.HasPrefix(chat, "g") && get(a.store, func(t *tx) bool { c, _ := t.chat(chat); return c.group != 0 }) {
		return
	}
	ctx, cancel := ctx30()
	defer cancel()
	seq := cl.next()
	f, err := cl.ask(ctx, presenceFrame(cl.cred.udid, []string{chat}, seq), func(f frame) bool {
		if f.kind != msgPresence {
			return false
		}
		n, _, err := readPresence(f.body)
		return err == nil && n == seq
	})
	if err != nil {
		return
	}
	_, all, _ := readPresence(f.body)
	for _, p := range all {
		ev := event{"ev": "presence", "user": chat, "state": "offline", "was": p.last / 1000}
		if p.online {
			ev["state"] = "online"
		} else if p.last == 0 {
			ev["state"] = "long"
		}
		emit(ev)
	}
}

func has(m message, query string) bool {
	return strings.Contains(strings.ToLower(shown(m.c)), query)
}

func (a *app) cmdSearch(c command) {
	if c.Limit <= 0 {
		c.Limit = 50
	}
	var out []event
	err := a.store.do(func(t *tx) error {
		all, err := t.search(c.Chat, c.Limit, func(m message) bool { return has(m, strings.ToLower(c.Query)) })
		for _, m := range all {
			out = append(out, answer(c.ID, a.messageEvent(t, m)))
		}
		return err
	})
	if err != nil {
		emitErr(c.ID, "search: %v", err)
		return
	}
	for _, ev := range out {
		emit(ev)
	}
	emit(answer(c.ID, event{"ev": "search_done", "note": "only what this computer got since it was linked"}))
}

// digitsOf: the digits of what looks like a phone number, else "".
func digitsOf(q string) string {
	var d strings.Builder
	for _, r := range q {
		switch {
		case r >= '0' && r <= '9':
			d.WriteRune(r)
		case !strings.ContainsRune("+-() .", r):
			return ""
		}
	}
	return d.String()
}

func (a *app) cmdFind(c command) {
	if c.ID == "" {
		return
	}
	done := event{"ev": "find_done"}
	defer func() { emit(answer(c.ID, done)) }()
	found := func(t *tx, kind, chat, title, sub, photo string) event {
		ev := event{"ev": "found", "kind": kind, "chat": chat, "title": title, "sub": sub}
		if photo != "" {
			ev["photo"] = photo
		}
		return answer(c.ID, ev)
	}
	if c.More {
		// who has this number: asked only for a whole one, once
		num := digitsOf(c.Query)
		cl := a.client()
		if len(num) < 7 || cl == nil {
			return
		}
		people, err := a.lookUp(cl, []string{"+" + num}, false)
		if err != nil {
			done["note"] = "Viber didn't say who has that number"
		} else if len(people) == 0 {
			done["note"] = "no Viber account has that number (with the country code?)"
		}
		for _, p := range people {
			emit(get(a.store, func(t *tx) event {
				return found(t, "person", p.member, a.name(t, p.member), "+"+num, a.photoOf(t, p.member))
			}))
		}
		return
	}
	q, num := strings.ToLower(c.Query), digitsOf(c.Query)
	if len(num) < 4 {
		num = ""
	}
	var out []event
	err := a.store.do(func(t *tx) error {
		people, err := t.contacts()
		if err != nil {
			return err
		}
		slices.SortFunc(people, func(x, y contact) int {
			return strings.Compare(strings.ToLower(first(x.saved, x.name)), strings.ToLower(first(y.saved, y.name)))
		})
		for _, p := range people {
			// members of groups who are neither saved nor written to are no
			// contacts
			if _, chat := t.chat(p.member); len(out) == 20 || p.member == a.me || p.saved == "" && !chat {
				continue
			}
			if strings.Contains(strings.ToLower(p.saved+"\n"+p.name), q) || num != "" && strings.Contains(p.phone, num) {
				out = append(out, found(t, "person", p.member, a.name(t, p.member), p.phone, a.photoOf(t, p.member)))
			}
		}
		chats, err := t.chats()
		if err != nil {
			return err
		}
		titles := map[string]chat{}
		for _, ch := range chats {
			titles[ch.id] = ch
			if ch.group != 0 && strings.Contains(strings.ToLower(a.title(t, ch)), q) {
				out = append(out, found(t, "group", ch.id, a.title(t, ch), "", a.chatPhoto(t, ch)))
			}
		}
		// messages and files apart, so that many of one don't hide the other
		for _, in := range []string{"messages", "files"} {
			all, err := t.search("", 40, func(m message) bool { return (m.c.Kind == "file") == (in == "files") && has(m, q) })
			if err != nil {
				return err
			}
			for _, m := range all {
				ev := a.messageEvent(t, m)
				ev["in"], ev["chat_title"] = in, a.title(t, titles[m.chat])
				if p := a.chatPhoto(t, titles[m.chat]); p != "" {
					ev["chat_photo"] = p
				}
				out = append(out, answer(c.ID, ev))
			}
		}
		return nil
	})
	if err != nil {
		done["note"] = err.Error()
	}
	for _, ev := range out {
		emit(ev)
	}
}

func (a *app) cmdOpenPerson(c command) {
	ev := get(a.store, func(t *tx) event { return a.chatEvent(t, t.direct(c.User)) })
	emit(ev)
	emit(answer(c.ID, event{"ev": "opened", "chat": c.User}))
}

// mentionsIn: where the names stand in a text.
func mentionsIn(c command, text string) (out []mention) {
	at := 0
	for _, m := range c.Mentions {
		i := strings.Index(text[at:], m.Text)
		if i < 0 || m.Text == "" {
			continue
		}
		start := units(text[:at+i])
		out = append(out, mention{start, start + units(m.Text), m.ID})
		at += i + len(m.Text)
	}
	return out
}

func (a *app) cmdSend(c command) {
	if strings.TrimSpace(c.Text) == "" {
		return
	}
	a.say(c, content{Kind: "text", Text: c.Text, Mentions: mentionsIn(c, c.Text)}, nil)
}

func (a *app) cmdSendFile(c command) {
	a.outbox <- func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
		defer cancel()
		p, err := prepare(ctx, c.Path, c.Caption, filepath.Join(a.dir, "files"))
		if err != nil {
			emitErr(c.ID, "send file: %v", err)
			return
		}
		a.say(c, p.c, p)
		if c.Caption != "" && p.c.Kind != "photo" && p.c.Kind != "video" {
			// others have no words of their own there
			a.say(command{Chat: c.Chat}, content{Kind: "text", Text: c.Caption}, nil)
		}
	}
}

// say puts a message of ours into its chat at once, and sends it in its turn.
func (a *app) say(c command, x content, p *prepared) {
	cl := a.client()
	if cl == nil {
		emitErr(c.ID, "not signed in")
		return
	}
	m := message{chat: c.Chat, id: fmt.Sprintf("out-%d-%s", cl.next(), hex.EncodeToString(random(3))), ts: time.Now().UnixMilli(), c: x, status: "sending"}
	if p != nil {
		m.path, m.thumb = p.path, p.thumb
	}
	err := a.change(func(b *batch) error {
		ch, ok := b.t.chat(c.Chat)
		if !ok {
			ch = b.t.direct(c.Chat)
		}
		if ch.gone {
			return errors.New("you are not in this group any more")
		}
		if c.ReplyTo != "" {
			q, ok := b.t.msg(c.Chat, c.ReplyTo)
			if !ok || q.token == 0 {
				return errors.New("the message to answer is not on Viber's server yet")
			}
			m.c.Quote = &quote{Token: q.token, Sender: q.sender, Media: mediaOf(q.c), Text: first(shown(q.c), label(q.c))}
		}
		m.timer = ch.timer
		ch.ts = max(ch.ts, m.ts)
		b.message(m, "")
		b.chat(ch.id)
		return errors.Join(b.t.putChat(ch), b.t.putMsg(m))
	})
	if err != nil {
		emitErr(c.ID, "send: %v", err)
		return
	}
	send := func() { a.post(cl, c.ID, m, p) }
	if p != nil {
		send() // in its turn already
	} else {
		a.outbox <- send
	}
}

func (a *app) post(cl *client, id string, m message, p *prepared) {
	ctx, cancel := context.WithTimeout(a.ctx, 10*time.Minute)
	defer cancel()
	token := int64(0)
	err := func() error {
		if p != nil {
			if _, err := cl.online(ctx); err != nil {
				return err
			}
			f, err := a.media.upload(ctx, p.path, p.c.File.Kind, p.still, a.isCommunity(m.chat))
			if err != nil {
				return err
			}
			f.Name = p.c.File.Name
			m.c.File = f
			if err := a.store.do(func(t *tx) error { return t.putMsg(m) }); err != nil {
				return err
			}
		}
		w, err := encoder{a.me}.message(m.c, m.thumb, 0, 0)
		if err != nil {
			return err
		}
		token, err = a.deliver(ctx, cl, m.chat, w, m.timer)
		return err
	}()
	e := a.change(func(b *batch) error {
		if _, ok := b.t.msg(m.chat, m.id); !ok {
			return nil // taken away meanwhile
		}
		if err != nil {
			b.say(event{"ev": "status", "chat": m.chat, "ids": []string{m.id}, "status": "failed"})
			return b.t.run(`UPDATE msgs SET status = 'failed' WHERE chat = ? AND id = ?`, m.chat, m.id)
		}
		old := m.id
		if e := b.t.deleteMsg(m); e != nil {
			return e
		}
		m.id, m.token, m.status, m.ts = fmt.Sprint(token), token, "sent", acceptedAt(token, time.Now().Add(time.Minute).UnixMilli())
		if m.ts > time.Now().UnixMilli() {
			m.ts = time.Now().UnixMilli()
		}
		if m.timer > 0 {
			m.ends = time.Now().UnixMilli() + int64(m.timer)*1000
			b.then(a.sweep)
		}
		if ch, ok := b.t.chat(m.chat); ok {
			ch.ts, ch.read = max(ch.ts, m.ts), max(ch.read, token)
			if e := b.t.putChat(ch); e != nil {
				return e
			}
		}
		ev := a.messageEvent(b.t, m)
		ev["replaces"] = old
		b.say(ev)
		b.chat(m.chat)
		return b.t.putMsg(m)
	})
	if err = errors.Join(err, e); err != nil {
		emitErr(id, "send: %v", err)
	} else if id != "" {
		emit(answer(id, event{"ev": "sent", "chat": m.chat, "message": m.id}))
	}
}

func (a *app) isCommunity(id string) bool {
	return get(a.store, func(t *tx) bool { c, _ := t.chat(id); return c.community })
}

// deliver encrypts a message and brings it to the server. After a lost
// connection the same bytes go out again: the server knows them by their
// number, and no key is used twice.
func (a *app) deliver(ctx context.Context, cl *client, id string, w *wire, timer int) (int64, error) {
	k := a.keysOf()
	if k == nil {
		return 0, errors.New("not signed in")
	}
	var f frame
	seq, ready, renewed := uint32(0), false, false
	for {
		cn, err := cl.online(ctx)
		if err != nil {
			return 0, err
		}
		if !ready {
			if seq, f, err = a.pack(ctx, cl, k, cn.client, id, w, timer); err == nil {
				ready = true
			}
		}
		var got frame
		if err == nil {
			got, err = cl.ask(ctx, f, func(f frame) bool {
				if f.kind != msgSendReply {
					return false
				}
				r, err := readSendReply(f.body)
				return err == nil && r.seq == seq
			})
		}
		if err != nil {
			// only a lost connection is worth another try
			if errors.Is(err, errOffline) || ready && ctx.Err() == nil {
				logf("sending is put off: %v", err)
				select {
				case <-time.After(a.pause(5 * time.Second)):
					continue
				case <-ctx.Done():
				}
			}
			return 0, err
		}
		r, err := readSendReply(got.body)
		if err != nil {
			return 0, err
		}
		if r.token != 0 {
			a.logged("a reply", cl.send(sendReplyAck(cl.cred.udid, r.token)))
		}
		ch := get(a.store, func(t *tx) chat { return t.chatOr(id) })
		if r.staleKeys() && !(ch.group != 0 && r.accepted()) && !renewed {
			// the other side has new devices: once more for those
			renewed, ready = true, false
			if ch.group != 0 {
				_, err = a.refreshGroup(ctx, cl, ch.group)
				a.wantGroupKey(cl, ch.group)
			} else {
				err = errors.Join(a.refreshKeys(ctx, cl, k, id), a.refreshKeys(ctx, cl, k, a.me))
			}
			a.logged("new keys", err)
			continue
		}
		if !r.accepted() {
			return 0, fmt.Errorf("Viber did not take the message (%d)", r.status)
		}
		return r.token, nil
	}
}

func (a *app) pause(d time.Duration) time.Duration {
	if a.pauses != nil {
		return a.pauses[0]
	}
	return d
}

func (a *app) keysOf() *keys {
	a.mu.Lock()
	acc := a.acc
	a.mu.Unlock()
	if acc == nil {
		return nil
	}
	identity, err := pairOf(acc.Identity)
	if err != nil {
		return nil
	}
	return &keys{identity: identity}
}

func (t *tx) chatOr(id string) chat {
	c, ok := t.chat(id)
	if !ok {
		c = t.direct(id)
	}
	return c
}

// pack encrypts a message for a chat. The keys it moves on are stored before
// anything is sent.
func (a *app) pack(ctx context.Context, cl *client, k *keys, conn uint32, id string, w *wire, timer int) (uint32, frame, error) {
	seq := cl.next()
	var f frame
	ch := get(a.store, func(t *tx) chat { return t.chatOr(id) })
	if ch.group == 0 {
		if get(a.store, func(t *tx) bool { all, _ := t.sessions(id); return len(all) == 0 }) {
			if err := a.refreshKeys(ctx, cl, k, id); err != nil {
				return 0, f, err
			}
		}
		err := a.store.do(func(t *tx) error {
			theirs, e1 := t.sessions(id)
			var own []peerSession
			var e2 error
			if id != a.me {
				own, e2 = t.sessions(a.me)
			}
			if err := errors.Join(e1, e2); err != nil {
				return err
			}
			if len(theirs) == 0 {
				return errUnreachable
			}
			var err error
			if f, theirs, own, err = sealDirect(id, seq, w, time.Now().UnixMilli(), timer, theirs, own); err != nil {
				return err
			}
			return errors.Join(t.moveSessions(id, theirs...), t.moveSessions(a.me, own...))
		})
		return seq, f, err
	}
	if !ch.community && get(a.store, func(t *tx) bool { return t.groupKey(ch.group) == nil }) {
		g, err := a.refreshGroup(ctx, cl, ch.group)
		if err != nil {
			return 0, f, err
		}
		if ch.community = g.community; g.encrypted {
			if err := a.awaitGroupKey(ctx, cl, ch.group); err != nil {
				return 0, f, err
			}
		}
	}
	err := a.store.do(func(t *tx) error {
		var err error
		key := t.groupKey(ch.group)
		if ch.community || key == nil {
			// a group without encryption
			f, err = plainGroupFrame(cl.cred.udid, ch.group, seq, w, time.Now().UnixMilli())
			return err
		}
		if f, key, err = sealGroup(ch.group, seq, w, time.Now().UnixMilli(), timer, conn, key); err != nil {
			return err
		}
		return t.putGroupKey(ch.group, key)
	})
	return seq, f, err
}

// sendAgain: somebody could not read messages of this account. Only those
// they were meant for may ask for them.
func (a *app) sendAgain(cl *client, k *keys, member string, tokens []int64) {
	for _, token := range tokens {
		var m message
		ok := get(a.store, func(t *tx) bool {
			var ok bool
			if m, ok = t.byToken(token); !ok || m.sender != "" {
				return false
			}
			if member == a.me || member == m.chat {
				return true
			}
			all, _ := t.members(m.chat)
			return slices.ContainsFunc(all, func(x groupMember) bool { return x.id == member })
		})
		if !ok || !a.wantedAgain.try(token) {
			continue
		}
		a.outbox <- func() {
			w, err := encoder{a.me}.message(m.c, m.thumb, m.token, m.ts)
			if err != nil {
				logf("sending again: %v", err)
				return
			}
			ctx, cancel := ctx30()
			defer cancel()
			copyToken, err := a.deliver(ctx, cl, m.chat, w, m.timer)
			if err != nil {
				logf("sending again: %v", err)
				return
			}
			// the receipts will be about the copy
			a.mu.Lock()
			a.copies[copyToken] = m.token
			a.mu.Unlock()
		}
	}
}

func (a *app) cmdRead(id, upTo string) {
	cl := a.client()
	token, _ := strconv.ParseInt(upTo, 10, 64)
	if cl == nil || token == 0 {
		return
	}
	var senders []string
	group, timer, news := int64(0), false, false
	err := a.change(func(b *batch) error {
		c, ok := b.t.chat(id)
		if !ok || token <= c.read {
			return nil
		}
		group = c.group
		all, err := rows(b.t, scanMsgs, `SELECT `+msgCols+` FROM msgs WHERE chat = ? AND sender != '' AND token > ? AND token <= ?`, id, c.read, token)
		if err != nil {
			return err
		}
		for _, m := range all {
			news, timer = true, timer || m.timer > 0
			senders = append(senders, m.sender)
		}
		return a.readHere(b, c, token)
	})
	if err != nil {
		logf("store: %v", err)
	}
	if !news {
		return
	}
	// offline this is lost for the sender, but the chat stays read here
	ctx, cancel := ctx30()
	defer cancel()
	f, kind := chatReadFrame(cl.cred.udid, id, token, timer, cl.next()), msgReadReply
	if group != 0 {
		f, kind = groupReadFrame(cl.cred.udid, group, token, senders, timer, cl.next()), msgGroupReadDone
	}
	_, err = cl.ask(ctx, f, func(f frame) bool { return f.kind == kind })
	a.logged("read", err)
}

func (a *app) cmdGet(id, msg string) {
	ev := get(a.store, func(t *tx) event {
		if m, ok := t.msg(id, msg); ok {
			return a.messageEvent(t, m)
		}
		// from before this computer was linked: the one who answered it
		// quoted it
		token, err := strconv.ParseInt(msg, 10, 64)
		if err != nil {
			return nil
		}
		m, err := scanMsg(t.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE chat = ? AND content LIKE ? LIMIT 1`, id, fmt.Sprintf(`%%"quote":{"token":%d,%%`, token)))
		if err != nil {
			return nil
		}
		q := m.c.Quote
		text := first(q.Text, "[a message from before this computer was linked]")
		return a.messageEvent(t, message{chat: id, id: msg, sender: q.Sender, ts: acceptedAt(token, m.ts), c: content{Kind: "text", Text: text}})
	})
	if ev != nil {
		ev["context"] = true
		emit(ev)
	}
}

func (a *app) own(c command) (m message, cl *client, err error) {
	if cl = a.client(); cl == nil {
		return m, nil, errors.New("not signed in")
	}
	ok := false
	m = get(a.store, func(t *tx) (m message) { m, ok = t.msg(c.Chat, c.Message); return m })
	if !ok {
		return m, nil, errors.New("no such message")
	}
	return m, cl, nil
}

func (a *app) cmdEdit(c command) {
	m, cl, err := a.own(c)
	if err == nil && (m.sender != "" || m.token == 0) {
		err = errors.New("only your own messages can be changed, once they are sent")
	}
	text := first(c.Text, c.Caption)
	if err == nil && !slices.Contains([]string{"text", "photo", "video"}, m.c.Kind) {
		err = errors.New("there is no text to change")
	}
	if err == nil {
		ctx, cancel := ctx30()
		defer cancel()
		_, err = a.deliver(ctx, cl, m.chat, encoder{a.me}.edit(m.token, text, mentionsIn(c, text)), 0)
	}
	if err == nil {
		err = a.change(func(b *batch) error {
			m, ok := b.t.msg(m.chat, m.id)
			if !ok {
				return nil
			}
			m.c.Text, m.edited = text, true
			m.c.Mentions = mentionsIn(c, text)
			b.message(m, "")
			b.chat(m.chat)
			return b.t.putMsg(m)
		})
	}
	if err != nil {
		emitErr(c.ID, "edit: %v", err)
	}
}

func (a *app) cmdDelete(c command) {
	m, cl, err := a.own(c)
	if err == nil && m.token != 0 && (c.Revoke == nil || *c.Revoke) && m.c.Kind != "event" {
		ctx, cancel := ctx30()
		defer cancel()
		member, group := m.chat, int64(0)
		if ch := get(a.store, func(t *tx) chat { return t.chatOr(m.chat) }); ch.group != 0 {
			member, group = "", ch.group
		}
		seq := cl.next()
		var f frame
		f, err = cl.ask(ctx, deleteFrame(cl.cred.udid, member, group, m.token, seq), func(f frame) bool {
			r := reader{b: f.body}
			if f.kind != msgDeletionReply {
				return false
			}
			r.skip(20)
			return r.u32() == seq && r.err == nil
		})
		if err == nil {
			r := reader{b: f.body}
			r.skip(20 + 4 + 8)
			if r.u8() != 0 || r.err != nil {
				err = errors.New("Viber does not delete this message for everyone")
			}
		}
	}
	if err == nil {
		err = a.change(func(b *batch) error {
			b.say(event{"ev": "deleted", "chat": m.chat, "ids": []string{m.id}})
			b.chat(m.chat)
			return b.t.deleteMsg(m)
		})
	}
	if err != nil {
		emitErr(c.ID, "delete: %v", err)
	}
}

func (a *app) cmdReact(c command) {
	m, cl, err := a.own(c)
	if err == nil && m.token == 0 {
		err = errors.New("it is not sent yet")
	}
	emoji := c.Emoji
	if c.On != nil && !*c.On {
		emoji = ""
	}
	if err == nil {
		before := ""
		ch := get(a.store, func(t *tx) chat {
			for _, r := range t.reactions(m.token) {
				if r.member == "" {
					before = r.emoji
				}
			}
			return t.chatOr(m.chat)
		})
		ctx, cancel := ctx30()
		defer cancel()
		if ch.group == 0 {
			to := &quote{Token: m.token, Sender: m.sender, Media: mediaOf(m.c), Text: m.c.Text}
			_, err = a.deliver(ctx, cl, m.chat, encoder{a.me}.reaction(to, emoji, before), 0)
		} else {
			seq := cl.next()
			err = a.askReaction(ctx, cl, reactionFrame(cl.cred.udid, ch.group, m.token, first(m.sender, a.me), emoji, before, seq), seq)
		}
	}
	if err == nil {
		err = a.change(func(b *batch) error { return a.reacted(b, m.chat, m.token, "", emoji) })
	}
	if err != nil {
		emitErr(c.ID, "react: %v", err)
	}
}

func (a *app) askReaction(ctx context.Context, cl *client, f frame, seq uint32) error {
	got, err := cl.ask(ctx, f, func(f frame) bool {
		r := reader{b: f.body}
		if f.kind != msgReactionReply {
			return false
		}
		r.i64()
		return r.u32() == seq && r.err == nil
	})
	if err != nil {
		return err
	}
	r := reader{b: got.body}
	r.skip(12)
	if code := r.u32(); code != 0 || r.err != nil {
		return fmt.Errorf("Viber did not take it (%d)", code)
	}
	return nil
}

func (a *app) cmdVote(c command) {
	m, cl, err := a.own(c)
	if err != nil || m.c.Kind != "poll" {
		emitErr(c.ID, "vote: no such poll")
		return
	}
	ch := get(a.store, func(t *tx) chat { return t.chatOr(m.chat) })
	ctx, cancel := ctx30()
	defer cancel()
	for _, o := range m.c.Options {
		on := slices.Contains(c.Options, fmt.Sprint(o.Token))
		was := get(a.store, func(t *tx) bool {
			return slices.ContainsFunc(t.reactions(o.Token), func(r reaction) bool { return r.member == "" })
		})
		if on == was || o.Token == 0 {
			continue
		}
		seq := cl.next()
		if err = a.askReaction(ctx, cl, voteFrame(cl.cred.udid, ch.group, o.Token, first(m.sender, a.me), on, seq), seq); err != nil {
			break
		}
		emoji := ""
		if on {
			emoji = viberReactions[0]
		}
		if err = a.change(func(b *batch) error { return a.reacted(b, m.chat, o.Token, "", emoji) }); err != nil {
			break
		}
	}
	if err != nil {
		emitErr(c.ID, "vote: %v", err)
	}
}

func (a *app) cmdInfo(id string) {
	ch := get(a.store, func(t *tx) chat { return t.chatOr(id) })
	if ch.group != 0 {
		if cl := a.client(); cl != nil {
			ctx, cancel := ctx30()
			_, err := a.refreshGroup(ctx, cl, ch.group)
			cancel()
			a.logged("a group", err)
		}
	}
	emit(get(a.store, func(t *tx) event {
		ch := t.chatOr(id)
		ev := event{"ev": "info", "chat": id}
		var text []string
		if ch.group == 0 {
			c, _ := t.contact(id)
			text = append(text, c.phone)
			if c.saved != "" && c.name != "" && c.saved != c.name {
				text = append(text, "calls themselves "+c.name)
			}
		} else {
			all, _ := t.members(id)
			ev["members"] = len(all)
			if ch.community {
				text = append(text, "a community: not encrypted")
			}
			if ch.gone {
				text = append(text, "you are not in this group any more")
			}
		}
		if ch.timer > 0 {
			text = append(text, "messages disappear "+(time.Duration(ch.timer)*time.Second).String()+" after they are read")
		}
		ev["text"] = strings.TrimSpace(strings.Join(text, "\n"))
		return ev
	}))
}

func (a *app) cmdMembers(id, query string) {
	q := strings.ToLower(query)
	people := get(a.store, func(t *tx) []event {
		out := []event{}
		all, _ := t.members(id)
		for _, m := range all {
			n := a.name(t, m.id)
			if m.id == a.me || !strings.Contains(strings.ToLower(n), q) || len(out) == 50 {
				continue
			}
			ev := event{"id": m.id, "name": n}
			if p := a.photoOf(t, m.id); p != "" {
				ev["avatar"] = p
			}
			out = append(out, ev)
		}
		return out
	})
	emit(event{"ev": "members", "chat": id, "query": query, "people": people})
}

// fileOf: where a file of the window's is kept.
func (a *app) fileOf(file string) string {
	sum := sha1.Sum([]byte(file))
	return filepath.Join(a.dir, "files", hex.EncodeToString(sum[:]))
}

func (a *app) cmdDownload(file string) {
	path := a.fileOf(file)
	kind, what, _ := strings.Cut(file, ":")
	var m message
	if kind == "m" || kind == "t" {
		chat, id, _ := strings.Cut(what, "|")
		m = get(a.store, func(t *tx) message { m, _ := t.msg(chat, id); return m })
		if m.path != "" && kind == "m" {
			// ours: it is here already
			if _, err := os.Stat(m.path); err == nil {
				emit(event{"ev": "file", "file": file, "path": m.path})
				return
			}
		}
	}
	if _, err := os.Stat(path); err == nil {
		emit(event{"ev": "file", "file": file, "path": path})
		return
	}
	a.mu.Lock()
	busy := a.getting[file]
	a.getting[file] = true
	media, cl := a.media, a.cli
	a.mu.Unlock()
	if busy {
		return
	}
	defer func() { a.mu.Lock(); delete(a.getting, file); a.mu.Unlock() }()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	err := errors.New("no such file")
	switch {
	case kind == "t" && len(m.thumb) > 0:
		if err = os.MkdirAll(filepath.Dir(path), 0o700); err == nil {
			err = os.WriteFile(path, m.thumb, 0o600)
		}
	case media == nil:
	case kind == "m" && m.c.File != nil:
		f := *m.c.File
		if err = nil; f.Download == "" && f.Object != 0 && cl != nil {
			f.Download, err = a.whereFile(ctx, cl, &f, get(a.store, func(t *tx) chat { c, _ := t.chat(m.chat); return c }))
		}
		if err == nil {
			err = media.download(ctx, &f, path, a.isCommunity(m.chat))
		}
	case kind == "p":
		owner, id, _ := strings.Cut(what, ":")
		err = media.photo(ctx, id, owner, path)
	case kind == "s":
		if id, e := strconv.ParseInt(what, 10, 64); e == nil {
			err = fetchURL(ctx, media.http, stickerURL(id), nil, path, maxFile, gifHost)
		}
	case kind == "u":
		err = fetchURL(ctx, media.http, what, nil, path, maxFile, gifHost)
	}
	if err != nil {
		logf("download: %v", err)
		return
	}
	emit(event{"ev": "file", "file": file, "path": path})
}
