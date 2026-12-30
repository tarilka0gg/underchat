// Chats and messages: what the chat server tells turned into protocol
// events, and the protocol's commands done on Reddit. Nothing of it is kept
// on disk: the server has every message.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"
)

// Reddit's own account, which writes the events that are not messages.
const systemUser = "@t2_1qwk:reddit.com"

// A person: what Reddit calls them, and where their picture is.
type person struct{ name, picture string }

type msg struct {
	id, sender string
	time       int64 // milliseconds
	c          content
	gone       bool
}

type reaction struct{ msg, sender, key string }

type room struct {
	id    string
	shown string // the id the app knows: another one for a chat begun here
	name  string
	topic string
	// a chat someone wants to begin: Reddit shows it as a request until it
	// is answered, and says nothing new about it by itself
	invite  bool
	hidden  bool // the user pressed "Ignore"
	spam    bool // Reddit put it into spam
	members map[string]bool
	whole   bool // members holds everybody
	msgs    map[string]*msg
	last    *msg
	unread  int
	places  map[string]string   // a page's oldest message → where the older go on
	reacts  map[string]reaction // by the reaction's own event id
	open    bool                // its history was asked for
}

func newRoom(id string) *room {
	return &room{id: id, shown: id, members: map[string]bool{}, msgs: map[string]*msg{}, places: map[string]string{}, reacts: map[string]reaction{}}
}

type app struct {
	dir, site, hs string
	http          *http.Client

	renewing sync.Mutex // one new chat key at a time
	mu       sync.Mutex // everything below
	ses      session
	me       string
	rooms    map[string]*room
	people   map[string]person
	muted    map[string]bool
	keys     []string // reactions seen: Reddit takes only its own
	stop     context.CancelFunc
	getting  map[string]bool
}

func newApp(dir string) *app {
	a := &app{dir: dir, site: "https://www.reddit.com", hs: "https://matrix.redditspace.com", http: &http.Client{}}
	a.reset()
	return a
}

func (a *app) reset() {
	a.me = ""
	a.rooms = map[string]*room{}
	a.people = map[string]person{}
	a.muted = map[string]bool{}
	a.getting = map[string]bool{}
	a.keys = nil
}

func ctx30() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), 30*time.Second)
}

// room by the id the app knows (mu held).
func (a *app) roomOf(shown string) *room {
	if r := a.rooms[shown]; r != nil && r.shown == shown {
		return r
	}
	for _, r := range a.rooms {
		if r.shown == shown {
			return r
		}
	}
	return nil
}

func (a *app) name(user string) string {
	if p := a.people[user]; p.name != "" {
		return p.name
	}
	return strings.TrimPrefix(strings.SplitN(user, ":", 2)[0], "@")
}

func (r *room) others(me string) []string {
	var out []string
	for u := range r.members {
		if u != me && u != systemUser {
			out = append(out, u)
		}
	}
	sort.Strings(out)
	return out
}

func (a *app) title(r *room) string {
	t := r.name
	if t == "" {
		var names []string
		for i, u := range r.others(a.me) {
			if i == 4 {
				names = append(names, "…")
				break
			}
			names = append(names, a.name(u))
		}
		t = strings.Join(names, ", ")
	}
	if t == "" {
		t = "chat"
	}
	if r.invite {
		t += " (request)"
	}
	return t
}

func (r *room) isGone() bool { return r.hidden || (r.spam && r.invite) }

func (a *app) chatEvent(r *room) event {
	ev := event{"ev": "chat", "id": r.shown, "title": a.title(r), "unread": r.unread, "order": int64(0)}
	if o := r.others(a.me); len(o) == 1 {
		ev["photo"] = "a:" + o[0]
	}
	if r.isGone() {
		ev["gone"] = true
		return ev
	}
	if m := r.last; m != nil {
		ev["order"] = m.time / 1000
		ev["last"] = event{"id": m.id, "from": a.name(m.sender), "text": lastText(m), "time": m.time / 1000, "mine": m.sender == a.me}
	} else {
		ev["order"] = int64(1)
	}
	return ev
}

func isGIF(c *content) bool {
	return c.Info.Mime == "image/gif" || strings.HasSuffix(strings.ToLower(c.URL), ".gif")
}

func lastText(m *msg) string {
	if m.c.MsgType == "m.image" {
		if isGIF(&m.c) {
			return "GIF"
		}
		return "📷 photo"
	}
	return m.c.Body
}

func (a *app) msgEvent(r *room, m *msg) event {
	ev := event{"ev": "message", "chat": r.shown, "id": m.id, "from": a.name(m.sender), "sender": m.sender, "avatar": "a:" + m.sender,
		"mine": m.sender == a.me, "text": m.c.Body, "time": m.time / 1000, "reactions": a.reactions(r, m.id)}
	if m.sender == a.me {
		ev["status"] = "sent"
	}
	switch m.c.MsgType {
	case "m.image":
		if m.c.NSFW {
			// a stranger may send these: blurred, with the way to the real one
			ev["text"] = "🔞 picture marked NSFW: " + a.mediaURL(m.c.URL)
			if m.c.Blurred != "" {
				ev["media"] = event{"kind": "photo", "file": "u:" + m.c.Blurred, "w": m.c.Info.W, "h": m.c.Info.H}
			}
			break
		}
		// "body" is the file's name, unless there is one of its own
		ev["text"] = ""
		if m.c.Filename != "" && m.c.Filename != m.c.Body {
			ev["text"] = m.c.Body
		}
		f := "u:" + m.c.URL
		media := event{"kind": "photo", "file": f, "w": m.c.Info.W, "h": m.c.Info.H}
		if isGIF(&m.c) {
			media["kind"] = "gif"
			media["anim"] = event{"file": f, "format": "gif"}
		}
		ev["media"] = media
	case "m.video", "m.audio", "m.file":
		ev["text"] = m.c.Body + "\n" + a.mediaURL(m.c.URL)
	case "m.emote":
		ev["text"] = "* " + a.name(m.sender) + " " + m.c.Body
	}
	if to := answers(m); to != "" {
		ev["reply_to"] = to
	}
	return ev
}

// answers: the message this one answers. On Reddit an answer is a place in
// a thread.
func answers(m *msg) string {
	if m.c.Relates.Reply.EventID != "" {
		return m.c.Relates.Reply.EventID
	}
	if m.c.Relates.Type == "m.thread" {
		return m.c.Relates.EventID
	}
	return ""
}

// reactions: a key is one of Reddit's own small pictures ("custom:…" in the
// protocol); a plain emoji stays one.
func (a *app) reactions(r *room, id string) []event {
	count, mine := map[string]int{}, map[string]bool{}
	for _, x := range r.reacts {
		if x.msg == id {
			count[x.key]++
			mine[x.key] = mine[x.key] || x.sender == a.me
		}
	}
	out := []event{}
	for k, n := range count {
		out = append(out, event{"emoji": shownKey(k), "count": n, "mine": mine[k]})
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i]["count"] != out[j]["count"] {
			return out[i]["count"].(int) > out[j]["count"].(int)
		}
		return out[i]["emoji"].(string) < out[j]["emoji"].(string)
	})
	return out
}

func shownKey(k string) string {
	if strings.Contains(k, ".") || strings.Contains(k, "/") {
		return "custom:" + k
	}
	return k
}

// takeProfile: Reddit's name and picture of a person.
func (a *app) takeProfile(user string, p *profile) (event, bool) {
	if user == "" || p == nil {
		return nil, false
	}
	old := a.people[user]
	now := old
	if p.Username != "" {
		now.name = p.Username
	}
	if pic := p.picture(); pic != "" {
		now.picture = pic
	}
	a.people[user] = now
	if now.picture != "" && old.picture == "" {
		return event{"ev": "avatar", "sender": user, "file": "a:" + user}, true
	}
	return nil, false
}

// take puts one event into a room (mu held), and gives what the app has to
// be told of it. live: it has just happened.
func (a *app) take(r *room, e *mxEvent, live bool) (out []event) {
	var c content
	if len(e.Content) > 0 {
		_ = json.Unmarshal(e.Content, &c)
	}
	switch e.Type {
	case "m.room.member":
		if e.StateKey == nil {
			return nil
		}
		u := *e.StateKey
		if c.Membership == "join" || c.Membership == "invite" {
			r.members[u] = true
		} else {
			delete(r.members, u)
		}
		if c.Display != "" && a.people[u].name == "" {
			p := a.people[u]
			p.name = c.Display
			a.people[u] = p
		}
		if ev, ok := a.takeProfile(u, e.Unsigned.Relations.Profile); ok {
			out = append(out, ev)
		}
	case "m.room.name":
		r.name = c.Name
	case "m.room.topic":
		r.topic = c.Topic
	case "com.reddit.profile":
		var p profile
		if json.Unmarshal(e.Content, &p) == nil {
			if m := r.msgs[p.Relates.EventID]; m != nil {
				if ev, ok := a.takeProfile(m.sender, &p); ok {
					out = append(out, ev)
				}
			}
		}
	case "com.reddit.invite_spam_status":
		r.spam = c.Status == "spam"
	case "m.reaction":
		t, key := c.Relates.EventID, c.Relates.Key
		if t == "" || key == "" {
			return nil
		}
		r.reacts[e.ID] = reaction{t, e.Sender, key}
		if !slices.Contains(a.keys, key) {
			a.keys = append(a.keys, key)
		}
		if live {
			out = append(out, event{"ev": "reactions", "chat": r.shown, "message": t, "reactions": a.reactions(r, t)})
		}
	case "m.room.redaction":
		id := e.Redacts
		if id == "" {
			id = c.Redacts
		}
		if x, ok := r.reacts[id]; ok {
			delete(r.reacts, id)
			return []event{{"ev": "reactions", "chat": r.shown, "message": x.msg, "reactions": a.reactions(r, x.msg)}}
		}
		if m := r.msgs[id]; m != nil {
			m.gone = true
			if r.last == m {
				r.last = r.newest()
			}
		}
		if id != "" {
			out = append(out, event{"ev": "deleted", "chat": r.shown, "ids": []string{id}})
		}
	case "m.room.message":
		if len(e.Unsigned.Redacted) > 0 || c.MsgType == "" || e.Sender == systemUser {
			return nil
		}
		if r.msgs[e.ID] != nil {
			// ours, told of by the answer to sending it
			return nil
		}
		m := &msg{id: e.ID, sender: e.Sender, time: e.Time, c: c}
		r.msgs[e.ID] = m
		if r.last == nil || m.time >= r.last.time {
			r.last = m
		}
		out = append(out, a.msgEvent(r, m))
	}
	return out
}

// takeOld: an event from the history. Who came and went long ago, and old
// names of the chat, say nothing about now.
func (a *app) takeOld(r *room, e *mxEvent) []event {
	switch e.Type {
	case "m.room.message", "m.reaction", "com.reddit.profile":
		return a.take(r, e, false)
	case "m.room.member":
		if e.StateKey != nil {
			if ev, ok := a.takeProfile(*e.StateKey, e.Unsigned.Relations.Profile); ok {
				return []event{ev}
			}
		}
	}
	return nil
}

func (r *room) newest() (m *msg) {
	for _, x := range r.msgs {
		if !x.gone && (m == nil || x.time > m.time) {
			m = x
		}
	}
	return m
}

// trim keeps memory small: the server has the old ones.
func (r *room) trim() {
	const most = 2000
	if len(r.msgs) <= most {
		return
	}
	all := make([]*msg, 0, len(r.msgs))
	for _, m := range r.msgs {
		all = append(all, m)
	}
	sort.Slice(all, func(i, j int) bool { return all[i].time < all[j].time })
	for _, m := range all[:most/4] {
		delete(r.msgs, m.id)
	}
}

func (a *app) stopSync() {
	a.mu.Lock()
	stop := a.stop
	a.stop = nil
	a.mu.Unlock()
	if stop != nil {
		stop()
	}
}

// connect signs in with the kept login and stays, being told of what is new.
func (a *app) connect(fresh bool) {
	a.stopSync()
	ctx, cancel := context.WithCancel(context.Background())
	a.mu.Lock()
	a.stop = cancel
	a.mu.Unlock()
	auth("connecting")
	since, told, fails := "", false, 0
	for ctx.Err() == nil {
		s, err := a.oneSync(ctx, since)
		if ctx.Err() != nil {
			return
		}
		if err != nil {
			if errors.Is(err, errSignedOut) || statusOf(err) == http.StatusUnauthorized {
				a.stopSync()
				emitErr("", "%v", errSignedOut)
				needLogin()
				return
			}
			logf("sync: %v", err)
			if statusOf(err) == http.StatusBadRequest && since != "" {
				since = "" // a place the server no longer knows
			}
			if fails == 0 && !told {
				emitErr("", "Reddit: %v", err)
			}
			// 2 s, 4 s … up to 2 minutes
			fails++
			select {
			case <-time.After(min(time.Second<<min(fails, 7), 2*time.Minute)):
			case <-ctx.Done():
			}
			continue
		}
		fails = 0
		first := since == ""
		a.onSync(s, first)
		since = s.Next
		if !told {
			told = true
			a.mu.Lock()
			me, name := a.me, a.name(a.me)
			a.mu.Unlock()
			auth("ready", "name", name, "id", me)
			a.tellAll()
			go a.missing(ctx)
			go a.watchRequests(ctx)
		}
	}
}

func (a *app) oneSync(ctx context.Context, since string) (*syncAnswer, error) {
	a.mu.Lock()
	me := a.me
	a.mu.Unlock()
	if me == "" {
		var who struct {
			UserID string `json:"user_id"`
		}
		c, cancel := context.WithTimeout(ctx, 30*time.Second)
		err := a.call(c, "GET", "/_matrix/client/v3/account/whoami", nil, &who)
		cancel()
		if err != nil {
			return nil, err
		}
		a.mu.Lock()
		a.me = who.UserID
		a.mu.Unlock()
	}
	if since == "" {
		return a.sync(ctx, "", 0)
	}
	// one request that waits: nothing wakes up while nothing happens
	return a.sync(ctx, since, 60*time.Second)
}

func (a *app) tellAll() {
	a.mu.Lock()
	var evs []event
	for _, r := range a.rooms {
		if !r.isGone() {
			evs = append(evs, a.chatEvent(r))
		}
	}
	a.mu.Unlock()
	for _, ev := range evs {
		emit(ev)
	}
}

func (a *app) onSync(s *syncAnswer, first bool) {
	var evs []event
	var holes, requests []string
	a.mu.Lock()
	for _, e := range s.Account.Events {
		if e.Type == "m.push_rules" {
			a.muted = mutedRooms(e.Content)
		}
	}
	for id, j := range s.Rooms.Join {
		r := a.rooms[id]
		if r == nil {
			r = newRoom(id)
			a.rooms[id] = r
		}
		wasGone, wasInvite := r.isGone(), r.invite
		r.invite = false
		for i := range j.State.Events {
			evs = append(evs, a.take(r, &j.State.Events[i], false)...)
		}
		r.whole = r.whole || len(r.members) > 1
		for _, e := range j.Account.Events {
			if e.Type == "com.reddit.hidden_chat" {
				var c content
				_ = json.Unmarshal(e.Content, &c)
				r.hidden = c.Hidden
			}
		}
		if j.Timeline.Limited && !first && r.open {
			holes = append(holes, id)
		}
		news := false
		for i := range j.Timeline.Events {
			e := &j.Timeline.Events[i]
			for _, ev := range a.take(r, e, !first) {
				if ev["ev"] == "message" {
					if first {
						continue // the app asks for the history it shows
					}
					news = true
					if e.Sender != a.me && !a.muted[id] && !r.isGone() {
						ev["notify"] = "text"
					}
				}
				evs = append(evs, ev)
			}
		}
		r.trim()
		if j.Unread != nil {
			r.unread = j.Unread.Count
		}
		for _, e := range j.Ephemeral.Events {
			evs = append(evs, a.ephemeral(r, &e)...)
		}
		if !first && (news || j.Unread != nil || len(j.Account.Events) > 0 || len(j.State.Events) > 0 || wasInvite) && !(wasGone && r.isGone()) {
			evs = append(evs, a.chatEvent(r))
		}
	}
	for id, in := range s.Rooms.Invite {
		if r := a.rooms[id]; r != nil && r.invite {
			continue
		}
		r := newRoom(id)
		r.invite, r.unread = true, 1
		for i := range in.State.Events {
			evs = append(evs, a.take(r, &in.State.Events[i], false)...)
		}
		// hidden until it is known not to be spam
		r.hidden = true
		a.rooms[id] = r
		requests = append(requests, id)
	}
	for id := range s.Rooms.Leave {
		if r := a.rooms[id]; r != nil {
			delete(a.rooms, id)
			evs = append(evs, event{"ev": "chat", "id": r.shown, "title": a.title(r), "order": 0, "gone": true})
		}
	}
	a.mu.Unlock()
	for _, ev := range evs {
		emit(ev)
	}
	for _, id := range holes {
		go a.fill(id)
	}
	if len(requests) > 0 {
		go func() {
			for _, id := range requests {
				a.lookAtRequest(id, !first)
			}
		}()
	}
}

// ephemeral: who is typing, and how far ours were read.
func (a *app) ephemeral(r *room, e *mxEvent) (out []event) {
	switch e.Type {
	case "m.typing":
		var c content
		_ = json.Unmarshal(e.Content, &c)
		for _, u := range c.UserIDs {
			if u != a.me {
				out = append(out, event{"ev": "action", "chat": r.shown, "user": u, "who": a.name(u), "action": "typing"})
			}
		}
	case "m.receipt":
		var c map[string]map[string]map[string]struct {
			TS int64 `json:"ts"`
		}
		if json.Unmarshal(e.Content, &c) != nil {
			return nil
		}
		for id, kinds := range c {
			for u := range kinds["m.read"] {
				m := r.msgs[id]
				if u == a.me || m == nil {
					continue
				}
				var ids []string
				for _, x := range r.msgs {
					if x.sender == a.me && x.time <= m.time {
						ids = append(ids, x.id)
					}
				}
				if len(ids) > 0 {
					sort.Strings(ids)
					out = append(out, event{"ev": "status", "chat": r.shown, "ids": ids, "status": "read"})
				}
			}
		}
	}
	return out
}

// mutedRooms: rooms whose push rule says to stay quiet.
func mutedRooms(raw json.RawMessage) map[string]bool {
	type rule struct {
		ID      string            `json:"rule_id"`
		Enabled bool              `json:"enabled"`
		Actions []json.RawMessage `json:"actions"`
	}
	var c struct {
		Global struct {
			Room     []rule `json:"room"`
			Override []rule `json:"override"`
		} `json:"global"`
	}
	out := map[string]bool{}
	if json.Unmarshal(raw, &c) != nil {
		return out
	}
	for _, r := range append(c.Global.Room, c.Global.Override...) {
		if r.Enabled && strings.HasPrefix(r.ID, "!") {
			loud := slices.ContainsFunc(r.Actions, func(a json.RawMessage) bool { return string(a) == `"notify"` })
			out[r.ID] = !loud
		}
	}
	return out
}

// missing: the first answer names 20 chats at most; the others are asked for
// one by one.
func (a *app) missing(ctx context.Context) {
	var j struct {
		Rooms []string `json:"joined_rooms"`
	}
	if err := a.call(ctx, "GET", "/_matrix/client/v3/joined_rooms", nil, &j); err != nil {
		logf("joined rooms: %v", err)
		return
	}
	for _, id := range j.Rooms {
		a.mu.Lock()
		r := a.rooms[id]
		if r != nil && !r.invite {
			a.mu.Unlock()
			continue
		}
		a.mu.Unlock()
		n := newRoom(id)
		n.hidden = a.isHidden(ctx, id)
		evs, _, err := a.older(ctx, id, "", 20)
		if ctx.Err() != nil {
			return
		}
		if err != nil {
			logf("chat: %v", err)
			continue
		}
		var name content
		_ = a.call(ctx, "GET", roomPath(id, "/state/m.room.name"), nil, &name)
		people := a.memberEvents(ctx, id)
		a.mu.Lock()
		if a.rooms[id] == nil {
			n.name = name.Name
			a.rooms[id] = n
			for i := range people {
				a.take(n, &people[i], false)
			}
			n.whole = len(people) > 0
			for i := len(evs) - 1; i >= 0; i-- {
				a.take(n, &evs[i], false)
			}
		}
		ev, gone := a.chatEvent(n), n.isGone()
		a.mu.Unlock()
		if !gone {
			emit(ev)
		}
	}
}

func (a *app) memberEvents(ctx context.Context, id string) []mxEvent {
	var m struct {
		Chunk []mxEvent `json:"chunk"`
	}
	if err := a.call(ctx, "GET", roomPath(id, "/members"), nil, &m); err != nil {
		logf("members: %v", err)
	}
	return m.Chunk
}

func (a *app) isHidden(ctx context.Context, id string) bool {
	a.mu.Lock()
	me := a.me
	a.mu.Unlock()
	var c content
	err := a.call(ctx, "GET", "/_matrix/client/v3/user/"+url.PathEscape(me)+"/rooms/"+url.PathEscape(id)+"/account_data/com.reddit.hidden_chat", nil, &c)
	return err == nil && c.Hidden
}

// lookAtRequest: what a chat someone wants to begin says, without taking it:
// that would show them it was seen. Ignored and spam ones stay away, as on
// Reddit.
func (a *app) lookAtRequest(id string, live bool) {
	ctx, cancel := ctx30()
	defer cancel()
	hidden := a.isHidden(ctx, id)
	evs, _, err := a.older(ctx, id, "", 30)
	if err != nil {
		logf("request: %v", err)
	}
	a.mu.Lock()
	r := a.rooms[id]
	if r == nil || !r.invite {
		a.mu.Unlock()
		return
	}
	r.hidden = hidden
	var news []event
	for i := len(evs) - 1; i >= 0; i-- {
		for _, ev := range a.take(r, &evs[i], false) {
			if ev["ev"] == "message" && ev["mine"] != true {
				if live {
					ev["notify"] = "text"
				}
				news = append(news, ev)
			}
		}
	}
	ev, gone := a.chatEvent(r), r.isGone()
	a.mu.Unlock()
	if gone {
		return
	}
	emit(ev)
	if live {
		for _, ev := range news {
			emit(ev)
		}
	}
}

// watchRequests looks again at chats not taken yet every 5 minutes: Reddit
// says nothing about new messages there. Without any, it does nothing.
func (a *app) watchRequests(ctx context.Context) {
	t := time.NewTicker(5 * time.Minute)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
		a.mu.Lock()
		var ids []string
		for id, r := range a.rooms {
			if r.invite && !r.isGone() {
				ids = append(ids, id)
			}
		}
		a.mu.Unlock()
		for _, id := range ids {
			a.lookAtRequest(id, true)
		}
	}
}

// fill: after a pause the server may leave messages out; the newest page
// again closes the hole in a history the app shows.
func (a *app) fill(id string) {
	ctx, cancel := ctx30()
	defer cancel()
	evs, _, err := a.older(ctx, id, "", 100)
	if err != nil {
		logf("fill: %v", err)
		return
	}
	a.mu.Lock()
	r := a.rooms[id]
	var out []event
	if r != nil {
		for i := len(evs) - 1; i >= 0; i-- {
			if evs[i].Type == "m.room.redaction" {
				out = append(out, a.take(r, &evs[i], false)...)
			}
			out = append(out, a.takeOld(r, &evs[i])...)
		}
	}
	a.mu.Unlock()
	for _, ev := range out {
		emit(ev)
	}
}
