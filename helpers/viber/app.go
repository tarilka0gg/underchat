// The account: signing in, and what the others say.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"
)

type app struct {
	dir   string
	store *store
	media *mediaServer

	mu       sync.Mutex
	acc      *account
	me       string
	cli      *client
	stop     context.CancelFunc
	linking  context.CancelFunc
	ctx      context.Context
	getting  map[string]bool
	copies   map[int64]int64 // a message that was sent again, and the one it is
	keyLocks map[string]*sync.Mutex
	endings  *time.Timer
	outbox   chan func()

	// the older chats, see history.go
	calling, fetching, askedPhone bool
	phonePause, phonePatience     time.Duration

	lookups, groupLookups, repairs, keyWanted, keyGiven, resends, wantedAgain *cooldown

	// for tests
	servers []string
	pauses  []time.Duration
	link    func() *linker
}

func newApp(dir string) (*app, error) {
	s, err := openStore(dir)
	if err != nil {
		return nil, err
	}
	a := &app{dir: dir, store: s, ctx: context.Background(), getting: map[string]bool{}, copies: map[int64]int64{},
		keyLocks: map[string]*sync.Mutex{}, outbox: make(chan func(), 1024),
		lookups: every(time.Hour), groupLookups: every(time.Minute), repairs: every(time.Minute), keyWanted: every(time.Minute),
		keyGiven: every(time.Minute), resends: every(time.Hour), wantedAgain: every(time.Hour)}
	a.phonePause, a.phonePatience = 600*time.Millisecond, 20*time.Second
	dropArchive(dir)
	a.link = func() *linker { return newLinker(&http.Client{Timeout: 30 * time.Second}) }
	go func() {
		// messages go out one at a time, in the order they were written
		for send := range a.outbox {
			send()
		}
	}()
	return a, nil
}

func (a *app) start() {
	var acc *account
	err := a.store.do(func(t *tx) error {
		if s := t.meta("account"); s != "" {
			acc = &account{}
			if err := json.Unmarshal([]byte(s), acc); err != nil {
				return err
			}
		}
		// what was still on its way when the helper ended may or may not
		// have got there; only the person can tell whether to send it anew
		return t.run(`UPDATE msgs SET status = 'failed' WHERE status = 'sending'`)
	})
	if err != nil {
		emitErr("", "the store: %v", err)
	}
	if acc == nil {
		needLogin()
		return
	}
	a.signedIn(acc)
}

// login links this computer: a new code is shown until one is scanned.
func (a *app) login() {
	ctx, cancel := context.WithCancel(context.Background())
	a.mu.Lock()
	if a.linking != nil {
		a.linking()
	}
	a.linking = cancel
	signedIn := a.acc != nil
	a.mu.Unlock()
	defer cancel()
	if signedIn {
		return
	}
	var acc *account
	var err error
	for range 5 {
		acc, err = a.link().link(ctx, func(code string) { auth("qr", "link", code) },
			func() { emit(event{"ev": "log", "text": "Viber: scanned, linking this computer…"}) })
		if ctx.Err() != nil {
			return
		}
		if !errors.Is(err, errCodeEnded) {
			break
		}
	}
	if err == nil {
		err = a.store.do(func(t *tx) error {
			if old := t.meta("member"); old != "" && old != acc.Member {
				// somebody else's messages do not belong here
				for _, table := range []string{"meta", "people", "chats", "members", "msgs", "reactions", "options", "received", "groupkeys", "identities"} {
					if err := t.run(`DELETE FROM ` + table); err != nil {
						return err
					}
				}
			}
			for _, table := range []string{"sessions", "prekeys"} {
				if err := t.run(`DELETE FROM ` + table); err != nil {
					return err
				}
			}
			return errors.Join(t.putPreKeys(acc.preKeys), t.setMeta("account", toJSON(acc)), t.setMeta("member", acc.Member),
				t.setCounter("logins", acc.loginsUsed), t.run(`DELETE FROM meta WHERE key IN ('recovered', 'phone book', 'book', 'communities')`))
		})
	}
	if err != nil {
		emitErr("", "%v", err)
		needLogin()
		return
	}
	a.signedIn(acc)
}

func (a *app) signedIn(acc *account) {
	identity, e1 := pairOf(acc.Identity)
	fallback, e2 := pairOf(acc.Fallback)
	ratchet, e3 := pairOf(acc.FallbackR)
	if err := errors.Join(e1, e2, e3); err != nil {
		emitErr("", "the account's keys are damaged: %v", err)
		needLogin()
		return
	}
	k := &keys{identity: identity, fallback: preKey{fallback, ratchet}}
	c := newClient(credentials{acc.UDID, acc.Key, acc.Member}, newProfile("underchat", identity.public, k.fallback))
	if a.servers != nil {
		c.servers = a.servers
	}
	if a.pauses != nil {
		c.pauses = a.pauses
	}
	c.login = func() (n int64, revision int) {
		_ = a.store.do(func(t *tx) error {
			n, revision = t.counter("logins")+1, max(int(t.counter("phone book")), 1)
			return t.setCounter("logins", n)
		})
		return n, revision
	}
	c.cursor = func() int64 { return get(a.store, func(t *tx) int64 { return t.counter("communities") }) }
	wasUp := true
	c.state = func(up bool, err error) {
		if up {
			go a.catchUp(c, k)
		} else {
			logf("no connection: %v", err)
		}
		if up != wasUp {
			emit(event{"ev": "log", "text": map[bool]string{true: "Viber: connected", false: "Viber: no connection, trying again"}[up]})
		}
		wasUp = up
	}
	ctx, cancel := context.WithCancel(context.Background())
	a.mu.Lock()
	a.acc, a.me, a.cli, a.stop, a.ctx, a.linking = acc, acc.Member, c, cancel, ctx, nil
	if a.media == nil {
		a.media = newMediaServer(acc.UDID)
	}
	a.media.udid = acc.UDID
	a.media.ask = func(ctx context.Context) (string, time.Time, error) { return a.pass(ctx, c) }
	a.mu.Unlock()
	a.listen(c, k)
	a.listenDevices(c, k)
	a.sayReady()
	a.change(func(b *batch) error {
		all, err := b.t.chats()
		for _, c := range all {
			b.chat(c.id)
		}
		return err
	})
	a.sweep()
	go func() {
		err := c.run(ctx)
		if !signedOut(err) {
			return
		}
		a.mu.Lock()
		a.acc, a.cli = nil, nil
		a.mu.Unlock()
		if err := a.store.do(func(t *tx) error { return t.run(`DELETE FROM meta WHERE key = 'account'`) }); err != nil {
			logf("store: %v", err)
		}
		emitErr("", "the phone has unlinked this computer from Viber")
		needLogin()
	}()
}

func (a *app) sayReady() {
	a.mu.Lock()
	acc := a.acc
	a.mu.Unlock()
	if acc == nil {
		return
	}
	name := get(a.store, func(t *tx) string { c, _ := t.contact(acc.Member); return c.name })
	auth("ready", "name", first(name, acc.Phone, "Viber"), "id", first(acc.Phone, acc.Member))
}

func (a *app) logout() {
	a.mu.Lock()
	if a.stop != nil {
		a.stop()
	}
	if a.linking != nil {
		a.linking()
	}
	a.acc, a.cli = nil, nil
	a.mu.Unlock()
	a.store.db.Close()
	for _, f := range []string{"viber.db", "viber.db-wal", "viber.db-shm"} {
		if err := os.Remove(filepath.Join(a.dir, f)); err != nil && !os.IsNotExist(err) {
			logf("logout: %v", err)
		}
	}
	if err := os.RemoveAll(filepath.Join(a.dir, "files")); err != nil {
		logf("logout: %v", err)
	}
	auth("logged_out")
}

func (a *app) client() *client {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.cli
}

// catchUp: what is asked for after every login.
func (a *app) catchUp(c *client, k *keys) {
	if get(a.store, func(t *tx) string { return t.meta("recovered") }) == "" {
		// the groups the account was in before
		if err := c.send(newFrame(449, func(w *writer) { w.raw(c.cred.udid) })); err != nil {
			logf("groups: %v", err)
		}
	}
	a.lookUp(c, []string{a.me}, true)
	// the phone does not look for linked computers: they have to begin the
	// sessions in which it sends them what it sends to others
	if err := a.refreshKeys(a.ctx, c, k, a.me); err != nil {
		logf("own keys: %v", err)
	}
	go a.oldChatsOnStart(c)
	err := a.store.do(func(t *tx) error {
		return t.run(`DELETE FROM received WHERE at < ?`, time.Now().Add(-90*24*time.Hour).UnixMilli())
	})
	if err != nil {
		logf("store: %v", err)
	}
}

func (a *app) pass(ctx context.Context, c *client) (string, time.Time, error) {
	if _, err := c.online(ctx); err != nil {
		return "", time.Time{}, err
	}
	seq := c.next()
	f, err := c.ask(ctx, newFrame(834, func(w *writer) { w.u32(seq) }), func(f frame) bool {
		if f.kind != msgPass {
			return false
		}
		n, _, _, err := readPass(f.body)
		return err == nil && n == seq
	})
	if err != nil {
		return "", time.Time{}, err
	}
	_, pass, end, err := readPass(f.body)
	return pass, time.UnixMilli(end), err
}

// batch: one change of the store, and what the window hears of it once that
// is done.
type batch struct {
	a      *app
	t      *tx
	events []event
	chats  []string
	after  []func()
	quiet  bool // the window hears nothing: it is told all at once later
}

func (b *batch) say(ev event)   { b.events = append(b.events, ev) }
func (b *batch) chat(id string) { b.chats = append(b.chats, id) }
func (b *batch) then(do func()) { b.after = append(b.after, do) }
func (b *batch) message(m message, notify string) {
	if b.quiet {
		return
	}
	ev := b.a.messageEvent(b.t, m)
	if notify != "" {
		ev["notify"] = notify
	}
	b.say(ev)
}

func (a *app) change(do func(b *batch) error) error {
	b := &batch{a: a}
	err := a.store.do(func(t *tx) error {
		b.t = t
		if err := do(b); err != nil {
			return err
		}
		if b.quiet {
			b.events, b.chats, b.after = nil, nil, nil
		}
		slices.Sort(b.chats)
		for _, id := range slices.Compact(b.chats) {
			if c, ok := t.chat(id); ok {
				b.say(a.chatEvent(t, c))
			}
		}
		return nil
	})
	if err != nil {
		return err
	}
	for _, ev := range b.events {
		emit(ev)
	}
	for _, do := range b.after {
		do()
	}
	return nil
}

// What the window is told.

func (a *app) name(t *tx, member string) string {
	if member == "" || member == a.me {
		c, _ := t.contact(a.me)
		return first(c.name, "You")
	}
	c, _ := t.contact(member)
	return first(c.saved, c.name, c.phone, "someone on Viber")
}

func (a *app) title(t *tx, c chat) string {
	switch {
	case c.group == 0 && c.id == a.me:
		return "My Notes"
	case c.group == 0:
		return a.name(t, c.id)
	case c.title != "":
		return c.title
	}
	return "a Viber group"
}

func (a *app) chatPhoto(t *tx, c chat) string {
	if c.group == 0 {
		return a.photoOf(t, c.id)
	}
	if c.icon == "" || strings.Trim(c.icon, "0") == "" {
		return ""
	}
	if c.community {
		return "p:community:" + c.icon
	}
	return "p:group:" + c.icon
}

func (a *app) photoOf(t *tx, member string) string {
	if c, _ := t.contact(member); strings.Trim(c.photo, "0") != "" {
		return "p:person:" + c.photo
	}
	return ""
}

func (a *app) chatEvent(t *tx, c chat) event {
	order := c.ts / 1000
	if order == 0 {
		order = 1 // nothing said here yet: at the end of the list
	}
	ev := event{"ev": "chat", "id": c.id, "title": a.title(t, c), "order": order, "unread": t.unread(c)}
	if p := a.chatPhoto(t, c); p != "" {
		ev["photo"] = p
	}
	if last, err := t.history(c.id, "", 1); err == nil && len(last) == 1 {
		m := last[0]
		ev["last"] = event{"id": m.id, "from": a.name(t, m.sender), "text": first(shown(m.c), label(m.c)), "time": m.ts / 1000, "mine": m.sender == ""}
	}
	return ev
}

const unknownText = "[a message this app can't show yet]"

// shown: the text of a message.
func shown(c content) string {
	switch c.Kind {
	case "file":
		if c.File != nil && c.File.Name != "" {
			return "📎 " + c.File.Name
		}
		return "📎 file"
	case "location":
		where := fmt.Sprintf("%.5f, %.5f", c.Lat, c.Lon)
		if c.Text != "" {
			return "📍 " + c.Text + "\n" + where
		}
		return "📍 " + where
	case "contact":
		return "👤 " + strings.TrimSpace(c.Name+" "+c.Phone)
	case "poll":
		return "📊 " + c.Text
	case "gif":
		if c.URL != "" && !gifHost(c.URL) {
			return "[GIF] " + c.URL
		}
		return ""
	case "unreadable":
		return "[this message can't be read here yet: asked for it again]"
	case "unsupported":
		return first(c.Text, unknownText)
	}
	return c.Text
}

// label: a word for a message without text.
func label(c content) string {
	return map[string]string{"photo": "[photo]", "video": "[video]", "round": "[video message]", "voice": "[voice message]",
		"gif": "[GIF]", "sticker": "[sticker]"}[c.Kind]
}

func (a *app) messageEvent(t *tx, m message) event {
	ev := event{"ev": "message", "chat": m.chat, "id": m.id, "from": a.name(t, m.sender), "sender": first(m.sender, a.me),
		"mine": m.sender == "", "text": shown(m.c), "time": m.ts / 1000}
	if p := a.photoOf(t, first(m.sender, a.me)); p != "" {
		ev["avatar"] = p
	}
	if m.sender == "" && m.status != "" {
		ev["status"] = m.status
	}
	if m.edited {
		ev["edited"] = true
	}
	if m.c.Forwarded {
		ev["forwarded"] = ""
	}
	if q := m.c.Quote; q != nil {
		ev["reply_to"] = fmt.Sprint(q.Token)
		if q.Text != "" {
			ev["quote"] = q.Text
		}
	}
	if md := a.mediaOf(m); md != nil {
		ev["media"] = md
	}
	if r := t.counts(m.token); r != nil {
		ev["reactions"] = r
	}
	if m.c.Kind == "poll" {
		ev["poll"] = pollOf(t, m)
	}
	return ev
}

// counts: the reactions to a message.
func (t *tx) counts(token int64) (out []event) {
	for _, r := range t.reactions(token) {
		i := slices.IndexFunc(out, func(e event) bool { return e["emoji"] == r.emoji })
		if i < 0 {
			out = append(out, event{"emoji": r.emoji, "count": 0, "mine": false})
			i = len(out) - 1
		}
		out[i]["count"] = out[i]["count"].(int) + 1
		if r.member == "" {
			out[i]["mine"] = true
		}
	}
	return out
}

func pollOf(t *tx, m message) event {
	voters := map[string]bool{}
	options := []event{}
	votes := 0
	for _, o := range m.c.Options {
		all := t.reactions(o.Token)
		mine := false
		for _, r := range all {
			voters[r.member] = true
			mine = mine || r.member == ""
		}
		votes += len(all)
		options = append(options, event{"id": fmt.Sprint(o.Token), "text": o.Text, "votes": len(all), "mine": mine})
	}
	for _, o := range options {
		o["percent"] = 0
		if votes > 0 {
			o["percent"] = o["votes"].(int) * 100 / votes
		}
	}
	return event{"question": m.c.Text, "options": options, "total": len(voters), "multiple": m.c.Multiple, "closed": false}
}

// mediaOf: the files of a message: "m:<chat>|<id>" the thing itself,
// "t:<chat>|<id>" its small picture, "s:<number>" a sticker, "u:<address>"
// an open picture.
func (a *app) mediaOf(m message) event {
	id := m.chat + "|" + m.id
	thumb := ""
	if len(m.thumb) > 0 {
		thumb = "t:" + id
	}
	c := m.c
	have := c.File != nil && (c.File.Download != "" || m.path != "")
	full := "m:" + id
	if !have {
		full = ""
	}
	size := int64(0)
	if c.File != nil {
		size = c.File.Size
	}
	play := event{"file": full, "duration": c.Ms / 1000, "size": size}
	switch c.Kind {
	case "photo":
		if first(full, thumb) == "" {
			return nil
		}
		return event{"kind": "photo", "file": first(full, thumb), "w": c.W, "h": c.H}
	case "video", "round":
		md := event{"kind": c.Kind, "file": thumb, "w": c.W, "h": c.H}
		if have {
			md["play"] = play
		}
		return md
	case "voice":
		if !have {
			return nil
		}
		return event{"kind": "voice", "file": "", "w": 0, "h": 0, "play": play}
	case "gif":
		if c.URL != "" {
			if !gifHost(c.URL) {
				return nil
			}
			full = "u:" + c.URL
		}
		if full == "" {
			return nil
		}
		return event{"kind": "gif", "file": thumb, "w": c.W, "h": c.H, "anim": event{"file": full, "format": "gif"}}
	case "sticker":
		if c.Sticker > 0 {
			return event{"kind": "sticker", "file": fmt.Sprintf("s:%d", c.Sticker), "w": 490, "h": 490}
		}
		if gifHost(c.URL) {
			return event{"kind": "sticker", "file": "u:" + c.URL, "w": 490, "h": 490}
		}
	}
	return nil
}

// What the others say.

// origin: where a message comes from.
type origin struct {
	token  int64
	sender string // "" = this account, on another device
	at     int64
	timer  int
	thumb  []byte
}

// self: "" stands for this account everywhere in the store.
func (a *app) self(member string) string {
	if member == a.me {
		return ""
	}
	return member
}

// apply does to a chat what a message says.
func (a *app) apply(b *batch, c chat, x action, o origin) error {
	if x.resent != 0 {
		// the first one will be delivered again and stay unreadable
		if _, err := b.t.isNew(x.resent); err != nil {
			return err
		}
		if m, ok := b.t.byToken(x.resent); ok && x.what != "new" && m.chat == c.id && m.c.Kind == "unreadable" {
			if err := b.t.deleteMsg(m); err != nil {
				return err
			}
			b.say(event{"ev": "deleted", "chat": m.chat, "ids": []string{m.id}})
		}
		o.token = x.resent
		if x.resentTime > 0 && x.resentTime < o.at {
			o.at = x.resentTime
		}
	}
	switch x.what {
	case "new":
		return a.insert(b, c, x.c, o)
	case "edit":
		m, ok := b.t.byToken(x.token)
		if !ok || m.chat != c.id || m.sender != o.sender {
			return nil
		}
		if m.c.Kind != "photo" && m.c.Kind != "video" {
			m.c.Kind, m.c.Mentions = "text", x.mentions
		}
		m.c.Text, m.edited = x.text, true
		b.message(m, "")
		b.chat(c.id)
		return b.t.putMsg(m)
	case "react":
		return a.reacted(b, c.id, x.token, o.sender, x.emoji)
	case "option":
		if err := b.t.run(`INSERT OR REPLACE INTO options (token, text) VALUES (?, ?)`, o.token, x.text); err != nil {
			return err
		}
		return a.pollChanged(b, c.id, o.token)
	}
	return nil
}

func (a *app) reacted(b *batch, chat string, token int64, member, emoji string) error {
	if err := b.t.react(token, member, emoji); err != nil {
		return err
	}
	if m, ok := b.t.byToken(token); ok {
		r := b.t.counts(token)
		if r == nil {
			r = []event{}
		}
		b.say(event{"ev": "reactions", "chat": m.chat, "message": m.id, "reactions": r})
		return nil
	}
	return a.pollChanged(b, chat, token)
}

// pollChanged: an option became known, or somebody voted for it.
func (a *app) pollChanged(b *batch, chat string, option int64) error {
	polls, err := rows(b.t, scanMsgs, `SELECT `+msgCols+` FROM msgs WHERE chat = ? AND content LIKE '{"kind":"poll"%' ORDER BY ts DESC LIMIT 50`, chat)
	if err != nil {
		return err
	}
	for _, m := range polls {
		if !slices.ContainsFunc(m.c.Options, func(o pollOption) bool { return o.Token == option }) {
			continue
		}
		b.optionTexts(&m.c)
		if err := b.t.putMsg(m); err != nil {
			return err
		}
		b.message(m, "")
	}
	return nil
}

// optionTexts: some apps only name the options, which came before the poll
// in messages of their own.
func (b *batch) optionTexts(c *content) {
	for i, o := range c.Options {
		if o.Text == "" {
			_ = b.t.QueryRow(`SELECT text FROM options WHERE token = ?`, o.Token).Scan(&c.Options[i].Text)
		}
	}
}

func (a *app) insert(b *batch, c chat, x content, o origin) error {
	id := fmt.Sprint(o.token)
	old, known := b.t.msg(c.id, id)
	if known && (old.c.Kind != "unreadable" || x.Kind == "unreadable") {
		return nil
	}
	if x.Quote != nil {
		x.Quote.Sender = a.self(b.t.resolve(x.Quote.Sender))
		if q, ok := b.t.byToken(x.Quote.Token); ok && x.Quote.Text == "" {
			x.Quote.Text = first(shown(q.c), label(q.c))
		}
	}
	forMe := x.Quote != nil && x.Quote.Sender == ""
	for i, m := range x.Mentions {
		if m.Member != "" {
			x.Mentions[i].Member = b.t.resolve(m.Member)
		}
		forMe = forMe || m.Member == "" || x.Mentions[i].Member == a.me
	}
	if x.Kind == "poll" {
		b.optionTexts(&x)
	}
	m := message{chat: c.id, id: id, token: o.token, sender: o.sender, ts: o.at, c: x, timer: o.timer, thumb: o.thumb}
	if o.sender == "" {
		m.status = "sent"
		if m.timer > 0 {
			m.ends = time.Now().UnixMilli() + int64(m.timer)*1000
		}
		// answering on the phone means that all before was read there
		c.read = max(c.read, o.token)
	}
	c.ts = max(c.ts, o.at)
	if err := errors.Join(b.t.putChat(c), b.t.putMsg(m)); err != nil {
		return err
	}
	notify := ""
	if o.sender != "" && x.Kind != "event" && x.Kind != "unreadable" && o.token > c.read && (!c.community || forMe) {
		notify = "text"
	}
	b.message(m, notify)
	b.chat(c.id)
	if m.ends > 0 {
		b.then(a.sweep)
	}
	if x.Kind == "unreadable" && o.sender != "" {
		// said aloud only if it stays that way
		b.then(func() {
			time.AfterFunc(30*time.Second, func() {
				a.logged("store", a.change(func(b *batch) error {
					if m, ok := b.t.msg(m.chat, m.id); ok && m.c.Kind == "unreadable" {
						b.message(m, "text")
					}
					return nil
				}))
			})
		})
	}
	return nil
}

func (a *app) logged(what string, err error) {
	if err != nil {
		logf("%s: %v", what, err)
	}
}

// once does what a message says unless it was delivered before, and tells
// the server that it is taken in: after that is stored, not sooner.
func (a *app) once(c *client, token int64, ack frame, do func(b *batch) error) error {
	err := a.change(func(b *batch) error {
		fresh, err := b.t.isNew(token)
		if err != nil || !fresh {
			return err
		}
		return do(b)
	})
	if err != nil {
		return err
	}
	return c.send(ack)
}

func unreadable(err error) bool { return errors.Is(err, errDecrypt) || errors.Is(err, errMalformed) }

func (a *app) listen(c *client, k *keys) {
	udid := c.cred.udid
	resolve := func(id string) string { return get(a.store, func(t *tx) string { return t.resolve(id) }) }
	nothing := func([]byte) error { return nil }

	// 134: all that waited is delivered; 846: a message was asked for again;
	// 60, 100: calls, which ring on the phone
	for _, kind := range []int{134, 846, 60, 100} {
		c.on[kind] = nothing
	}
	c.on[217] = func(body []byte) error {
		n, err := communitiesCursor(body)
		if err != nil || n == 0 {
			return err
		}
		return a.store.do(func(t *tx) error { return t.setCounter("communities", n) })
	}

	// messages
	c.on[msgDirect] = func(body []byte) error {
		m, err := readDirect(body)
		if err != nil {
			return err
		}
		member, sender := resolve(m.member), a.me
		if m.flags&fromOwnDevice == 0 {
			sender = resolve(m.member)
		}
		// before the message: it is shown with the name
		if m.flags&fromOwnDevice == 0 {
			a.learn(c, person{member: member, name: m.name})
		} else {
			a.learn(c, person{member: member})
		}
		o := origin{token: m.token, sender: a.self(sender), at: m.at, timer: m.timer}
		ack := receivedAck(m.token, 0, "")
		err = a.once(c, m.token, ack, func(b *batch) error {
			// what the phone sent is encrypted for the session with the other
			// person, or for that with the phone
			for _, who := range []string{member, sender} {
				s, ok := b.t.session(who, m.session)
				if !ok {
					continue
				}
				s, w, err := m.open(s)
				if err != nil {
					return err
				}
				if err := b.t.moveSessions(who, s); err != nil {
					return err
				}
				o.thumb = w.thumb
				return a.apply(b, b.t.direct(member), decodeMessage(w), o)
			}
			return fmt.Errorf("%w: no session with that device", errDecrypt)
		})
		if unreadable(err) {
			logf("a direct message: %v", err)
			a.logged("store", a.change(func(b *batch) error { return a.insert(b, b.t.direct(member), content{Kind: "unreadable"}, o) }))
			a.repairKeys(c, k, sender, m.session, m.token)
			a.askAgain(c, sender, m.token)
			err = a.giveUp(c, m.token, m.at, ack)
		}
		return err
	}
	c.on[msgGroup] = func(body []byte) error {
		m, err := readGroup(body)
		if err != nil {
			return err
		}
		sender := resolve(m.sender)
		if m.flags&fromOwnDevice != 0 {
			sender = a.me
		}
		a.learn(c, person{member: sender, name: m.name})
		o := origin{token: m.token, sender: a.self(sender), at: m.at, timer: m.timer}
		err = a.once(c, m.token, receivedAck(m.token, 0, ""), func(b *batch) error {
			key := b.t.groupKey(m.group)
			if key == nil {
				return fmt.Errorf("%w: no key of the group", errDecrypt)
			}
			key, w, err := m.open(key)
			if err != nil {
				return err
			}
			if err := b.t.putGroupKey(m.group, key); err != nil {
				return err
			}
			o.thumb = w.thumb
			return a.apply(b, b.t.grouped(m.group), decodeMessage(w), o)
		})
		if unreadable(err) {
			logf("a group message: %v", err)
			a.logged("store", a.change(func(b *batch) error { return a.insert(b, b.t.grouped(m.group), content{Kind: "unreadable"}, o) }))
			a.wantGroupKey(c, m.group)
			a.askAgain(c, sender, m.token)
			err = c.send(receivedAck(m.token, int(m.flags&0x10)<<11|0x4006, "group_ratchet_missing"))
		}
		a.learnGroup(c, m.group)
		return err
	}
	plain := func(read func([]byte) (*plainIn, error)) func([]byte) error {
		return func(body []byte) error {
			m, err := read(body)
			if err != nil {
				return err
			}
			sender := resolve(m.sender)
			o := origin{token: m.token, sender: a.self(sender), at: m.at, timer: m.timer, thumb: m.c.thumb}
			if m.own {
				o.sender = ""
			} else {
				a.learn(c, person{member: sender, name: m.name})
			}
			err = a.once(c, m.token, receivedAck(m.token, 0, ""), func(b *batch) error {
				if m.group == 0 {
					return a.apply(b, b.t.direct(sender), decodeMessage(&m.c), o)
				}
				ch := b.t.grouped(m.group)
				ch.title = first(m.groupName, ch.title)
				return a.apply(b, ch, decodeMessage(&m.c), o)
			})
			if m.group != 0 {
				a.learnGroup(c, m.group)
			}
			return err
		}
	}
	c.on[msgPlainDirect] = plain(readPlainDirect)
	c.on[msgPlainGroup] = plain(readPlainGroup)
	c.on[61] = func(body []byte) error {
		// a missed call
		r := reader{b: body}
		token, caller := r.i64(), r.str()
		r.skip(24)
		name := r.strOr()
		video := r.u8Or(0) == 2
		r.strOr()
		at := time.Now().UnixMilli()
		if r.more() {
			at = r.ms()
		}
		if r.more() { // of a group: only the phone can say more
			return r.err
		}
		caller = resolve(caller)
		what := "📞 missed call"
		if video {
			what = "📞 missed video call"
		}
		ack := newFrame(64, func(w *writer) { w.i64(token).u8(2).u8(0).u8(0).u8(0).i32(0).i64(0) })
		err := a.once(c, token, ack, func(b *batch) error {
			return a.insert(b, b.t.direct(caller), content{Kind: "text", Text: what}, origin{token: token, sender: caller, at: at})
		})
		a.learn(c, person{member: caller, name: name})
		return err
	}

	// what happens to messages
	c.on[msgReaction] = func(body []byte) error {
		x, err := readReaction(body)
		if err != nil {
			return err
		}
		member := a.self(resolve(x.member))
		if x.own {
			member = ""
		}
		return a.once(c, x.token, tokenAck(338, x.token), func(b *batch) error {
			return a.reacted(b, groupID(x.group), x.message, member, x.emoji)
		})
	}
	c.on[msgDeletion] = func(body []byte) error {
		r := reader{b: body}
		r.skip(20)
		member, group, token := r.str(), r.i64(), r.i64()
		if r.err != nil {
			return r.err
		}
		id := groupID(group)
		if group == 0 {
			id = resolve(member)
		}
		if err := a.change(func(b *batch) error { return a.deleted(b, id, token) }); err != nil {
			return err
		}
		return c.send(udidTokenAck(363, udid, token))
	}
	c.on[msgReceipt] = func(body []byte) error {
		token, read, ack, err := readReceipt(body)
		if err != nil {
			return err
		}
		a.mu.Lock()
		is, ok := a.copies[token]
		a.mu.Unlock()
		if !ok {
			is = token
		}
		status := "delivered"
		if read {
			status = "read"
		}
		err = a.change(func(b *batch) error {
			if m, ok := b.t.byToken(is); ok {
				return b.advance(m.chat, is, true, status)
			}
			return nil
		})
		if err == nil && ack {
			err = c.send(tokenAck(86, token))
		}
		return err
	}
	seen := func(chat func(*reader) string, ack int) func([]byte) error {
		return func(body []byte) error {
			r := reader{b: body}
			r.skip(20)
			at := len(body) - len(r.b)
			id := chat(&r)
			who := body[at : len(body)-len(r.b)]
			var last int64
			var flags uint32
			if ack == 165 {
				last, flags = r.i64(), r.u32()
			} else {
				flags, last = r.u32(), r.i64Or()
			}
			if r.err != nil {
				return r.err
			}
			err := a.change(func(b *batch) error {
				self, others := readBy(flags)
				c, ok := b.t.chat(id)
				if !ok {
					return nil
				}
				if self {
					if err := a.readHere(b, c, last); err != nil {
						return err
					}
				}
				if others {
					return b.advance(id, last, false, "read")
				}
				return nil
			})
			if err != nil {
				return err
			}
			return c.send(newFrame(ack, func(w *writer) { w.raw(udid).raw(who).i64(last).u32(flags) }))
		}
	}
	c.on[msgChatRead] = seen(func(r *reader) string { return resolve(r.str()) }, 165)
	c.on[msgGroupRead] = seen(func(r *reader) string { return groupID(r.i64()) }, 131)
	c.on[msgResend] = func(body []byte) error {
		member, token, messages, err := readResend(body)
		if err != nil {
			return err
		}
		if err := c.send(tokenAck(848, token)); err != nil {
			return err
		}
		a.sendAgain(c, k, resolve(member), messages)
		return nil
	}
	typing := func(chat, member string, on bool) {
		what := ""
		if on {
			what = "typing"
		}
		who := get(a.store, func(t *tx) string { return a.name(t, member) })
		emit(event{"ev": "action", "chat": chat, "user": member, "who": who, "action": what})
	}
	c.on[msgTyping] = func(body []byte) error {
		r := reader{b: body}
		r.skip(20)
		member, on := resolve(r.str()), r.u8Or(1) != 0
		if r.err == nil {
			typing(member, member, on)
		}
		return r.err
	}
	c.on[msgGroupTyping] = func(body []byte) error {
		r := reader{b: body}
		group, member, on := r.i64(), resolve(r.str()), r.u8() != 0
		if r.err == nil {
			typing(groupID(group), member, on)
		}
		return r.err
	}
	c.on[msgTimer] = func(body []byte) error {
		x, err := readTimer(body)
		if err != nil {
			return err
		}
		member := resolve(x.member)
		ack := newFrame(481, func(w *writer) { w.i64(x.token).u16(0) })
		return a.once(c, x.token, ack, func(b *batch) error {
			ch := b.t.direct(member)
			if x.group != 0 {
				ch = b.t.grouped(x.group)
			}
			text := "took a screenshot"
			switch x.kind {
			case 0:
				ch.timer = x.seconds
				return b.t.putChat(ch)
			case 1:
				ch.timer = x.seconds
				text = "messages stay here from now on"
				if x.seconds > 0 {
					text = "messages now disappear " + (time.Duration(x.seconds) * time.Second).String() + " after they are read"
				}
			case 2:
			default:
				return nil
			}
			return a.insert(b, ch, content{Kind: "event", Text: text}, origin{token: x.token, sender: a.self(member), at: acceptedAt(x.token, time.Now().UnixMilli())})
		})
	}
	a.listenKeys(c, k)
	a.listenPeople(c)
	a.listenGroups(c, k)
}

func (b *batch) advance(chat string, upTo int64, one bool, status string) error {
	ids, err := b.t.advance(chat, upTo, one, status)
	if len(ids) > 0 {
		b.say(event{"ev": "status", "chat": chat, "ids": ids, "status": status})
	}
	return err
}

func (a *app) deleted(b *batch, chat string, token int64) error {
	m, ok := b.t.byToken(token)
	if !ok || m.chat != chat {
		return nil
	}
	b.say(event{"ev": "deleted", "chat": chat, "ids": []string{m.id}})
	b.chat(chat)
	return b.t.deleteMsg(m)
}

// readHere: the chat was read up to there; what disappears begins to.
func (a *app) readHere(b *batch, c chat, token int64) error {
	if token <= c.read {
		return nil
	}
	c.read = token
	b.chat(c.id)
	b.then(a.sweep)
	return errors.Join(b.t.putChat(c), b.t.run(`UPDATE msgs SET ends = ? + timer * 1000 WHERE chat = ? AND timer > 0 AND ends = 0 AND sender != '' AND token <= ?`,
		time.Now().UnixMilli(), c.id, token))
}

// sweep takes away the messages whose time has come, and wakes up for the
// next one.
func (a *app) sweep() {
	next := int64(0)
	err := a.change(func(b *batch) error {
		all, err := rows(b.t, scanMsgs, `SELECT `+msgCols+` FROM msgs WHERE ends > 0 AND ends <= ?`, time.Now().UnixMilli())
		if err != nil {
			return err
		}
		for _, m := range all {
			if err := a.deleted(b, m.chat, m.token); err != nil {
				return err
			}
			b.then(func() { a.logged("a file", removeIfThere(a.fileOf("m:"+m.chat+"|"+m.id))) })
		}
		return b.t.QueryRow(`SELECT coalesce(min(ends), 0) FROM msgs WHERE ends > 0`).Scan(&next)
	})
	if err != nil {
		logf("store: %v", err)
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.endings != nil {
		a.endings.Stop()
		a.endings = nil
	}
	if next > 0 {
		a.endings = time.AfterFunc(max(time.Until(time.UnixMilli(next)), time.Second), a.sweep)
	}
}

func removeIfThere(path string) error {
	if err := os.Remove(path); err != nil && !os.IsNotExist(err) {
		return err
	}
	return nil
}

func (a *app) askAgain(c *client, sender string, token int64) {
	if a.resends.try(token) {
		a.logged("asking again", c.send(resendFrame(sender, token, c.next())))
	}
}

// giveUp: the server says an unreadable message again and again for a day.
func (a *app) giveUp(c *client, token, at int64, ack frame) error {
	if time.Since(time.UnixMilli(at)) < 24*time.Hour {
		return nil
	}
	return a.once(c, token, ack, func(*batch) error { return nil })
}
