// The app's commands done on Reddit.
package main

import (
	"bytes"
	"context"
	"crypto/sha1"
	"encoding/hex"
	"encoding/json"
	"image"
	_ "image/gif"
	_ "image/jpeg"
	_ "image/png"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"time"
)

// history walks back from `before` ("" = the newest) until it has `limit`
// messages; the other events on the way are taken too.
func (a *app) history(ctx context.Context, r *room, before string, limit int) ([]event, error) {
	a.mu.Lock()
	from, known := r.places[before]
	id := r.id
	a.mu.Unlock()
	if before == "" {
		from = ""
	} else if !known {
		// a page this run has not seen: the server says where the message is
		var c struct {
			Start string `json:"start"`
		}
		if err := a.call(ctx, "GET", roomPath(id, "/context/"+url.PathEscape(before)+"?limit=0"), nil, &c); err != nil {
			return nil, err
		}
		from = c.Start
	}
	if before != "" && from == "" {
		return nil, nil // the beginning of the chat
	}
	var out []event
	for page := 0; page < 20 && len(out) < limit; page++ {
		evs, next, err := a.older(ctx, id, from, max(limit, 20))
		if err != nil {
			return nil, err
		}
		a.mu.Lock()
		// all of them first: names come after the messages they belong to
		for i := len(evs) - 1; i >= 0; i-- {
			a.takeOld(r, &evs[i])
		}
		oldest := ""
		for i := range evs {
			if m := r.msgs[evs[i].ID]; m != nil && !m.gone && m.id != before {
				out = append(out, a.msgEvent(r, m))
				oldest = m.id
			}
		}
		if oldest != "" {
			r.places[oldest] = next
		}
		a.mu.Unlock()
		if next == "" {
			break
		}
		from = next
	}
	slices.Reverse(out)
	return out, nil
}

func (a *app) cmdHistory(c command) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	limit := c.Limit
	if limit <= 0 {
		limit = 50
	}
	a.mu.Lock()
	r := a.roomOf(c.Chat)
	if r != nil && c.ID == "" {
		r.open = true
	}
	fresh := r != nil && strings.HasPrefix(r.id, "new:")
	a.mu.Unlock()
	done := answer(c.ID, event{"ev": "history_done", "chat": c.Chat})
	if r == nil || fresh {
		emit(done)
		return
	}
	a.membersOnce(ctx, r)
	var out []event
	var err error
	if at := c.Around + c.After; at != "" {
		out, err = a.part(ctx, r, at, limit, c.After != "")
	} else {
		out, err = a.history(ctx, r, c.Before, limit)
	}
	if err != nil {
		emitErr(c.ID, "history: %v", err)
		if c.ID == "" {
			emit(done)
		}
		return
	}
	for _, ev := range out {
		emit(answer(c.ID, ev))
	}
	emit(done)
}

// part: the messages around one, or after it.
func (a *app) part(ctx context.Context, r *room, at string, limit int, after bool) ([]event, error) {
	var c struct {
		Before []mxEvent `json:"events_before"`
		Event  mxEvent   `json:"event"`
		After  []mxEvent `json:"events_after"`
		Start  string    `json:"start"`
	}
	if after {
		limit *= 2
	}
	if err := a.call(ctx, "GET", roomPath(r.id, "/context/"+url.PathEscape(at)+"?limit="+itoa(limit)), nil, &c); err != nil {
		return nil, err
	}
	slices.Reverse(c.Before)
	all := append(append(c.Before, c.Event), c.After...)
	if after {
		all = c.After
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	var out []event
	for i := range all {
		a.takeOld(r, &all[i])
		if m := r.msgs[all[i].ID]; m != nil && !m.gone {
			if len(out) == 0 && !after {
				r.places[m.id] = c.Start
			}
			out = append(out, a.msgEvent(r, m))
		}
	}
	return out, nil
}

// membersOnce: everybody in a chat, asked for when it is opened first.
func (a *app) membersOnce(ctx context.Context, r *room) []string {
	a.mu.Lock()
	whole, invite, id := r.whole, r.invite, r.id
	a.mu.Unlock()
	if !whole && !invite {
		evs := a.memberEvents(ctx, id)
		a.mu.Lock()
		for i := range evs {
			a.take(r, &evs[i], false)
		}
		r.whole = len(evs) > 0
		a.mu.Unlock()
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	return r.others("")
}

func (a *app) cmdSearch(c command) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	limit := c.Limit
	if limit <= 0 {
		limit = 50
	}
	q := strings.ToLower(c.Query)
	a.mu.Lock()
	var in []*room
	for _, r := range a.rooms {
		if (c.Chat == "" && !r.isGone()) || r.shown == c.Chat {
			in = append(in, r)
		}
	}
	a.mu.Unlock()
	note := "searched the messages read so far; name a chat to search further back"
	if c.Chat != "" && len(in) == 1 {
		note = "searched the newest 2000 messages of this chat"
		before := ""
		for n := 0; n < 20; n++ {
			page, err := a.history(ctx, in[0], before, 100)
			if err != nil || len(page) == 0 || page[0]["id"] == before {
				break
			}
			before = page[0]["id"].(string)
		}
	}
	a.mu.Lock()
	var out []event
	for _, r := range in {
		for _, m := range r.msgs {
			if !m.gone && strings.Contains(strings.ToLower(m.c.Body), q) {
				out = append(out, a.msgEvent(r, m))
			}
		}
	}
	a.mu.Unlock()
	slices.SortFunc(out, func(x, y event) int { return int(y["time"].(int64) - x["time"].(int64)) })
	for _, ev := range out[:min(limit, len(out))] {
		emit(answer(c.ID, ev))
	}
	emit(answer(c.ID, event{"ev": "search_done", "note": note}))
}

var redditName = regexp.MustCompile(`^[A-Za-z0-9_-]{3,20}$`)

// cmdFind: chats and people known here; with enter also the Reddit user of
// just that name.
func (a *app) cmdFind(c command) {
	q := strings.ToLower(strings.TrimPrefix(strings.TrimPrefix(strings.TrimSpace(c.Query), "u/"), "@"))
	if q == "" {
		emit(answer(c.ID, event{"ev": "find_done"}))
		return
	}
	a.mu.Lock()
	var out []event
	known := false
	for _, r := range a.rooms {
		if r.isGone() || !strings.Contains(strings.ToLower(a.title(r)), q) {
			continue
		}
		ev := event{"ev": "found", "kind": "group", "chat": r.shown, "title": a.title(r), "sub": itoa(len(r.members)) + " people"}
		if o := r.others(a.me); len(o) == 1 {
			ev["kind"], ev["photo"], ev["sub"] = "person", "a:"+o[0], "u/"+a.name(o[0])
			known = known || strings.EqualFold(a.name(o[0]), q)
		}
		out = append(out, ev)
	}
	for _, r := range a.rooms {
		for _, m := range r.msgs {
			if !m.gone && !r.isGone() && strings.Contains(strings.ToLower(m.c.Body), q) {
				ev := a.msgEvent(r, m)
				ev["in"], ev["chat_title"] = "messages", a.title(r)
				out = append(out, ev)
			}
		}
	}
	a.mu.Unlock()
	for _, ev := range out[:min(len(out), 60)] {
		emit(answer(c.ID, ev))
	}
	if c.More && !known && redditName.MatchString(q) {
		ctx, cancel := ctx30()
		defer cancel()
		if id, name, pic, err := a.about(ctx, q); err == nil {
			user := "@t2_" + id + ":reddit.com"
			a.mu.Lock()
			a.people[user] = person{name, pic}
			a.mu.Unlock()
			emit(answer(c.ID, event{"ev": "found", "kind": "person", "user": user, "title": name, "sub": "u/" + name, "photo": "a:" + user}))
		}
	}
	emit(answer(c.ID, event{"ev": "find_done"}))
}

// about: a Reddit user's id, name and picture.
func (a *app) about(ctx context.Context, name string) (id, real, pic string, err error) {
	a.mu.Lock()
	cookie := a.ses.Cookie
	a.mu.Unlock()
	resp, body, err := a.web(ctx, a.site+"/user/"+url.PathEscape(name)+"/about.json", cookie)
	if err != nil {
		return
	}
	if resp.StatusCode != http.StatusOK {
		return "", "", "", &apiError{status: resp.StatusCode}
	}
	var r struct {
		Data struct {
			ID   string `json:"id"`
			Name string `json:"name"`
			Icon string `json:"icon_img"`
			Snoo string `json:"snoovatar_img"`
		} `json:"data"`
	}
	if err = json.Unmarshal(body, &r); err != nil {
		return
	}
	if r.Data.ID == "" {
		return "", "", "", &apiError{status: http.StatusNotFound}
	}
	p := profile{Icon: r.Data.Icon, Snoovatar: r.Data.Snoo}
	return r.Data.ID, r.Data.Name, p.picture(), nil
}

// cmdOpenPerson: a chat with someone. Reddit is told of it only with the
// first message: an empty one would already show up as a request.
func (a *app) cmdOpenPerson(c command) {
	if !strings.HasPrefix(c.User, "@t2_") {
		emitErr(c.ID, "not a Reddit user")
		return
	}
	a.mu.Lock()
	var r *room
	for _, x := range a.rooms {
		if o := x.others(a.me); len(o) == 1 && o[0] == c.User && x.name == "" && !x.isGone() {
			r = x
		}
	}
	if r == nil {
		r = newRoom("new:" + c.User)
		r.members[c.User], r.members[a.me], r.whole = true, true, true
		a.rooms[r.id] = r
	}
	ev := a.chatEvent(r)
	a.mu.Unlock()
	emit(ev)
	emit(answer(c.ID, event{"ev": "opened", "chat": ev["id"]}))
}

// ready: the room to write into. A chat begun here is made now, a request
// taken now, as on Reddit.
func (a *app) ready(ctx context.Context, shown string) (*room, error) {
	a.mu.Lock()
	r := a.roomOf(shown)
	if r == nil {
		a.mu.Unlock()
		return nil, errNoChat
	}
	id, invite := r.id, r.invite
	a.mu.Unlock()
	if user, fresh := strings.CutPrefix(id, "new:"); fresh {
		var made struct {
			ID string `json:"room_id"`
		}
		in := event{"invite": []string{user}, "is_direct": true, "preset": "trusted_private_chat"}
		if err := a.call(ctx, "POST", "/_matrix/client/v3/createRoom", in, &made); err != nil {
			return nil, err
		}
		a.mu.Lock()
		delete(a.rooms, id)
		if x := a.rooms[made.ID]; x != nil {
			// told of by the server already: that one, under the id shown here
			x.shown, r = r.shown, x
		} else {
			r.id = made.ID
			a.rooms[made.ID] = r
		}
		a.mu.Unlock()
	} else if invite {
		if err := a.call(ctx, "POST", roomPath(id, "/join"), event{}, nil); err != nil {
			return nil, err
		}
		a.mu.Lock()
		r.invite, r.unread = false, 0
		ev := a.chatEvent(r)
		a.mu.Unlock()
		emit(ev)
	}
	return r, nil
}

var errNoChat = &apiError{Text: "no such chat"}

func (a *app) say(c command, chat string, what event) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	r, err := a.ready(ctx, chat)
	if err != nil {
		emitErr(c.ID, "send: %v", err)
		return
	}
	if c.ReplyTo != "" {
		root := c.ReplyTo
		a.mu.Lock()
		if m := r.msgs[c.ReplyTo]; m != nil && m.c.Relates.Type == "m.thread" && m.c.Relates.EventID != "" {
			root = m.c.Relates.EventID
		}
		a.mu.Unlock()
		what["m.relates_to"] = event{"rel_type": "m.thread", "event_id": root, "m.in_reply_to": event{"event_id": c.ReplyTo}}
	}
	id, err := a.put(ctx, r.id, "m.room.message", what)
	if err != nil {
		emitErr(c.ID, "send: %v", err)
		return
	}
	raw, _ := json.Marshal(what)
	e := mxEvent{Type: "m.room.message", ID: id, Time: time.Now().UnixMilli(), Content: raw}
	a.mu.Lock()
	e.Sender = a.me
	out := a.take(r, &e, true)
	out = append(out, a.chatEvent(r))
	a.mu.Unlock()
	for _, ev := range out {
		emit(ev)
	}
	if c.ID != "" {
		emit(answer(c.ID, event{"ev": "sent", "chat": chat, "message": id}))
	}
}

func (a *app) cmdSend(c command) {
	if strings.TrimSpace(c.Text) == "" {
		return
	}
	a.say(c, c.Chat, event{"msgtype": "m.text", "body": c.Text})
}

func (a *app) cmdSendFile(c command) {
	b, err := os.ReadFile(c.Path)
	if err != nil {
		emitErr(c.ID, "send file: %v", err)
		return
	}
	kind := http.DetectContentType(b)
	if !slices.Contains([]string{"image/jpeg", "image/png", "image/gif", "image/webp"}, kind) {
		emitErr(c.ID, "Reddit's chat takes only pictures (JPEG, PNG, GIF, WebP)")
		return
	}
	most := 20
	if kind == "image/gif" {
		most = 100
	}
	if len(b) > most<<20 {
		emitErr(c.ID, "too big: Reddit takes up to %d MB", most)
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	// before anything is uploaded: is there such a chat?
	if _, err := a.ready(ctx, c.Chat); err != nil {
		emitErr(c.ID, "send file: %v", err)
		return
	}
	name := filepath.Base(c.Path)
	ans, err := a.request(ctx, "POST", "/_matrix/media/v3/upload?filename="+url.QueryEscape(name), kind, b)
	var up struct {
		URI string `json:"content_uri"`
	}
	if err == nil {
		err = json.Unmarshal(ans, &up)
	}
	if err != nil || up.URI == "" {
		emitErr(c.ID, "upload: %v", err)
		return
	}
	info := event{"mimetype": kind, "size": len(b)}
	if ic, _, err := image.DecodeConfig(bytes.NewReader(b)); err == nil {
		info["w"], info["h"] = ic.Width, ic.Height
	}
	a.say(c, c.Chat, event{"msgtype": "m.image", "body": name, "url": up.URI, "info": info})
	if strings.TrimSpace(c.Caption) != "" {
		// pictures have no words of their own there
		a.say(command{}, c.Chat, event{"msgtype": "m.text", "body": c.Caption})
	}
}

func (a *app) cmdRead(chat, id string) {
	a.mu.Lock()
	r := a.roomOf(chat)
	if r == nil || r.invite || strings.HasPrefix(r.id, "new:") {
		// a request is not told that it was seen
		a.mu.Unlock()
		return
	}
	if id == "" && r.last != nil {
		id = r.last.id
	}
	had := r.unread
	r.unread = 0
	ev := a.chatEvent(r)
	room := r.id
	a.mu.Unlock()
	if had > 0 {
		emit(ev)
	}
	if id == "" {
		return
	}
	ctx, cancel := ctx30()
	defer cancel()
	if err := a.call(ctx, "POST", roomPath(room, "/read_markers"), event{"m.fully_read": id, "m.read": id}, nil); err != nil {
		logf("read: %v", err)
	}
}

func (a *app) cmdGet(chat, id string) {
	ctx, cancel := ctx30()
	defer cancel()
	a.mu.Lock()
	r := a.roomOf(chat)
	have := r != nil && r.msgs[id] != nil
	a.mu.Unlock()
	if r == nil {
		return
	}
	if !have {
		var e mxEvent
		if err := a.call(ctx, "GET", roomPath(r.id, "/event/"+url.PathEscape(id)), nil, &e); err != nil {
			logf("get: %v", err)
			return
		}
		a.mu.Lock()
		a.takeOld(r, &e)
		a.mu.Unlock()
	}
	a.mu.Lock()
	m := r.msgs[id]
	var ev event
	if m != nil && !m.gone {
		ev = a.msgEvent(r, m)
		ev["context"] = true
	}
	a.mu.Unlock()
	if ev != nil {
		emit(ev)
	}
}

func (a *app) redact(ctx context.Context, room, id string) error {
	return a.call(ctx, "PUT", roomPath(room, "/redact/"+url.PathEscape(id)+"/"+txn()), event{}, nil)
}

func (a *app) cmdDelete(chat, id string) {
	ctx, cancel := ctx30()
	defer cancel()
	a.mu.Lock()
	r := a.roomOf(chat)
	a.mu.Unlock()
	if r == nil {
		return
	}
	if err := a.redact(ctx, r.id, id); err != nil {
		emitErr("", "delete: %v", err)
		return
	}
	a.mu.Lock()
	raw, _ := json.Marshal(event{"redacts": id})
	out := append(a.take(r, &mxEvent{Type: "m.room.redaction", Redacts: id, Content: raw}, true), a.chatEvent(r))
	a.mu.Unlock()
	for _, ev := range out {
		emit(ev)
	}
}

func (a *app) cmdReact(chat, id, emoji string, on bool) {
	ctx, cancel := ctx30()
	defer cancel()
	key := strings.TrimPrefix(emoji, "custom:")
	a.mu.Lock()
	r := a.roomOf(chat)
	if r == nil {
		a.mu.Unlock()
		return
	}
	mine := ""
	for rid, x := range r.reacts {
		if x.msg == id && x.key == key && x.sender == a.me {
			mine = rid
		}
	}
	a.mu.Unlock()
	var err error
	switch {
	case on && mine == "":
		var rid string
		rid, err = a.put(ctx, r.id, "m.reaction", event{"m.relates_to": event{"rel_type": "m.annotation", "event_id": id, "key": key}})
		if err == nil {
			a.mu.Lock()
			r.reacts[rid] = reaction{id, a.me, key}
			a.mu.Unlock()
		} else if strings.Contains(err.Error(), "not supported") {
			err = &apiError{Text: "Reddit takes only its own reactions, not " + emoji}
		}
	case !on && mine != "":
		if err = a.redact(ctx, r.id, mine); err == nil {
			a.mu.Lock()
			delete(r.reacts, mine)
			a.mu.Unlock()
		}
	}
	if err != nil {
		emitErr("", "react: %v", err)
	}
	// also when it failed: the window has shown it already
	a.mu.Lock()
	ev := event{"ev": "reactions", "chat": chat, "message": id, "reactions": a.reactions(r, id)}
	a.mu.Unlock()
	emit(ev)
}

// cmdReactionChoices: Reddit tells nobody which reactions there are, so
// those seen in the user's chats are offered.
func (a *app) cmdReactionChoices(id string) {
	a.mu.Lock()
	out := []string{}
	for _, k := range a.keys {
		out = append(out, shownKey(k))
	}
	a.mu.Unlock()
	emit(event{"ev": "reaction_choices", "for": id, "emojis": out})
}

func (a *app) cmdInfo(chat string) {
	ctx, cancel := ctx30()
	defer cancel()
	a.mu.Lock()
	r := a.roomOf(chat)
	a.mu.Unlock()
	if r == nil {
		return
	}
	a.membersOnce(ctx, r)
	a.mu.Lock()
	text := r.topic
	o := r.others(a.me)
	if len(o) == 1 {
		text = "reddit.com/user/" + a.name(o[0])
	}
	if r.invite {
		text += "\nA chat request: your first message accepts it."
	}
	ev := event{"ev": "info", "chat": chat, "text": strings.TrimSpace(text)}
	if len(o) > 1 {
		ev["members"] = len(o) + 1
	}
	a.mu.Unlock()
	emit(ev)
}

func (a *app) cmdMembers(chat, query string) {
	ctx, cancel := ctx30()
	defer cancel()
	a.mu.Lock()
	r := a.roomOf(chat)
	a.mu.Unlock()
	people := []event{}
	if r != nil {
		for _, u := range a.membersOnce(ctx, r) {
			a.mu.Lock()
			n := a.name(u)
			a.mu.Unlock()
			if strings.Contains(strings.ToLower(n), strings.ToLower(query)) && len(people) < 50 {
				people = append(people, event{"id": u, "name": n, "avatar": "a:" + u})
			}
		}
	}
	emit(event{"ev": "members", "chat": chat, "query": query, "people": people})
}

// Files are "u:<address>" (a message's picture), "e:<key>" (a reaction) or
// "a:<user>" (a person's picture).
func (a *app) cmdDownload(file string) {
	sum := sha1.Sum([]byte(file))
	path := filepath.Join(a.dir, "files", hex.EncodeToString(sum[:]))
	st, err := os.Stat(path)
	if err == nil && (!strings.HasPrefix(file, "a:") || time.Since(st.ModTime()) < 7*24*time.Hour) {
		emit(event{"ev": "file", "file": file, "path": path})
		return
	}
	a.mu.Lock()
	busy := a.getting[file]
	a.getting[file] = true
	a.mu.Unlock()
	if busy {
		return
	}
	defer func() { a.mu.Lock(); delete(a.getting, file); a.mu.Unlock() }()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	b, err := a.fetch(ctx, file)
	if err != nil || len(b) == 0 {
		logf("download: %v", err)
		return
	}
	_ = os.MkdirAll(filepath.Dir(path), 0o700)
	tmp := path + ".part"
	if os.WriteFile(tmp, b, 0o600) != nil || os.Rename(tmp, path) != nil {
		return
	}
	emit(event{"ev": "file", "file": file, "path": path})
}

func (a *app) fetch(ctx context.Context, file string) ([]byte, error) {
	kind, what, _ := strings.Cut(file, ":")
	switch kind {
	case "u":
		return a.picture(ctx, a.mediaURL(what))
	case "e":
		if !strings.Contains(what, "/") {
			what = "https://i.redd.it/" + what
		}
		return a.picture(ctx, a.mediaURL(what))
	case "a":
		a.mu.Lock()
		p := a.people[what]
		a.mu.Unlock()
		if p.picture == "" && p.name != "" {
			_, _, pic, err := a.about(ctx, p.name)
			if err != nil {
				return nil, err
			}
			a.mu.Lock()
			p.picture = pic
			a.people[what] = p
			a.mu.Unlock()
		}
		if p.picture == "" {
			return nil, nil
		}
		return a.picture(ctx, a.mediaURL(p.picture))
	}
	return nil, &apiError{Text: "no such file"}
}
