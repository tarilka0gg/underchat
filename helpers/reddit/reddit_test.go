package main

import (
	"bufio"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"html"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// A stand-in for www.reddit.com and its chat server.
type fake struct {
	t       *testing.T
	mu      sync.Mutex
	log     []string
	token   string
	made    int
	signed  map[string]bool
	syncs   chan string
	joined  bool
	started bool
}

const (
	me   = "@t2_me:reddit.com"
	anna = "@t2_anna:reddit.com"
	bob  = "@t2_bob:reddit.com"
)

func jwt(end time.Time, n int) string {
	b := base64.RawURLEncoding.EncodeToString
	return b([]byte(`{"alg":"x"}`)) + "." + b(fmt.Appendf(nil, `{"exp":%d,"n":%d}`, end.Unix(), n)) + ".sig"
}

func mxMsg(id, from, body string, at int64) string {
	return fmt.Sprintf(`{"type":"m.room.message","event_id":%q,"sender":%q,"origin_server_ts":%d,"content":{"msgtype":"m.text","body":%q}}`, id, from, at, body)
}

func member(user, name string) string {
	return fmt.Sprintf(`{"type":"m.room.member","event_id":"$m%s","sender":%q,"state_key":%q,"origin_server_ts":1,"content":{"membership":"join","displayname":%q}}`, name, user, user, name)
}

func (f *fake) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	f.mu.Lock()
	f.log = append(f.log, r.Method+" "+r.URL.RequestURI()+" "+string(body))
	f.mu.Unlock()
	p := r.URL.Path
	fail := func(status int, what string) {
		w.WriteHeader(status)
		fmt.Fprint(w, what)
	}
	if p == "/chat/" {
		c := r.Header.Get("Cookie")
		if strings.Contains(c, "token_v2") {
			f.t.Error("the old chat key was sent along")
		}
		if !strings.Contains(c, "reddit_session=good") {
			fmt.Fprint(w, "<html>log in</html>")
			return
		}
		f.mu.Lock()
		f.made++
		f.token = jwt(time.Now().Add(24*time.Hour), f.made)
		tok := f.token
		f.mu.Unlock()
		fmt.Fprintf(w, `<html><rs-app theme="x" token="%s"></rs-app>`, html.EscapeString(`{"token":"`+tok+`","expires":1}`))
		return
	}
	if strings.HasPrefix(p, "/user/") {
		if strings.Contains(p, "carol") {
			fmt.Fprint(w, `{"data":{"id":"carol","name":"Carol","icon_img":"`+"http://"+r.Host+`/pic.png?x=1"}}`)
			return
		}
		fail(404, "{}")
		return
	}
	if p == "/pic.png" || strings.HasPrefix(p, "/_matrix/media/v3/download/") {
		if r.Header.Get("Authorization")+r.Header.Get("Cookie") != "" {
			f.t.Error("a login was sent with a picture")
		}
		fmt.Fprint(w, "PNG "+p)
		return
	}
	if p == loginPath {
		var in struct{ Type, Token string }
		_ = json.Unmarshal(body, &in)
		if in.Type != "com.reddit.token" {
			fail(400, "{}")
			return
		}
		f.mu.Lock()
		f.signed[in.Token] = true
		f.mu.Unlock()
		fmt.Fprintf(w, `{"user_id":%q}`, me)
		return
	}
	f.mu.Lock()
	ok := r.Header.Get("Authorization") == "Bearer "+f.token && f.signed[f.token]
	f.mu.Unlock()
	if !ok {
		fail(401, `{"errcode":"M_UNKNOWN_TOKEN","error":"unknown token"}`)
		return
	}
	switch {
	case strings.HasSuffix(p, "/whoami"):
		fmt.Fprintf(w, `{"user_id":%q}`, me)
	case strings.HasSuffix(p, "/sync"):
		if r.URL.Query().Get("filter") != "" {
			f.t.Error("sync with a filter: Reddit leaves reactions out")
		}
		if r.URL.Query().Get("since") == "" {
			fmt.Fprintf(w, `{"next_batch":"s1","rooms":{"join":{"!a:reddit.com":{"state":{"events":[%s,%s]},"timeline":{"events":[%s]},"unread_notifications":{"notification_count":2}}},
"invite":{"!req:reddit.com":{"invite_state":{"events":[%s]}},"!spam:reddit.com":{"invite_state":{"events":[%s]}},"!ign:reddit.com":{"invite_state":{"events":[%s]}}}}}`,
				member(me, "me"), member(anna, "Anna"), mxMsg("$3", anna, "third", 3000), member(bob, "Bob"), member("@t2_s:reddit.com", "Spam"), member("@t2_i:reddit.com", "Ign"))
			return
		}
		select {
		case s := <-f.syncs:
			fmt.Fprint(w, s)
		case <-r.Context().Done():
		}
	case strings.HasSuffix(p, "/joined_rooms"):
		fmt.Fprint(w, `{"joined_rooms":["!a:reddit.com","!old:reddit.com"]}`)
	case strings.HasSuffix(p, "/account_data/com.reddit.hidden_chat"):
		if strings.Contains(p, "!ign") {
			fmt.Fprint(w, `{"hidden":true}`)
			return
		}
		fail(404, `{"errcode":"M_NOT_FOUND"}`)
	case strings.HasSuffix(p, "/state/m.room.name"):
		fmt.Fprint(w, `{"name":"old friends"}`)
	case strings.HasSuffix(p, "/members"):
		fmt.Fprintf(w, `{"chunk":[%s,%s]}`, member(me, "me"), member(bob, "Bob"))
	case strings.HasSuffix(p, "/messages"):
		switch {
		case strings.Contains(p, "!spam"):
			fmt.Fprint(w, `{"chunk":[`+mxMsg("$s", "@t2_s:reddit.com", "buy", 5)+`,{"type":"com.reddit.invite_spam_status","event_id":"$st","content":{"status":"spam"}}],"end":"t0_0"}`)
		case strings.Contains(p, "!req"), strings.Contains(p, "!ign"), strings.Contains(p, "!old"):
			fmt.Fprint(w, `{"chunk":[`+mxMsg("$r"+p[len(p)-14:len(p)-9], bob, "hello?", 2000)+`],"end":"t0_0"}`)
		case r.URL.Query().Get("from") == "":
			fmt.Fprint(w, `{"chunk":[`+mxMsg("$3", anna, "third", 3000)+`,{"type":"m.room.member","event_id":"$x","state_key":"`+anna+`","sender":"x","content":{"membership":"leave"}},`+mxMsg("$2", me, "second", 2000)+`],"end":"p2"}`)
		case r.URL.Query().Get("from") == "p2":
			fmt.Fprint(w, `{"chunk":[`+mxMsg("$1", anna, "first", 1000)+`],"end":"t0_0"}`)
		default:
			f.t.Errorf("asked for a page after the beginning: %s", r.URL)
			fmt.Fprint(w, `{"chunk":[],"end":"t0_0"}`)
		}
	case strings.Contains(p, "/send/m.reaction/"):
		if strings.Contains(string(body), "👍") {
			fail(400, `{"errcode":"M_INVALID_ARGUMENT_VALUE","error":"reaction key is not supported"}`)
			return
		}
		fmt.Fprint(w, `{"event_id":"$react"}`)
	case strings.Contains(p, "/send/"):
		f.mu.Lock()
		f.made++
		n := f.made
		f.mu.Unlock()
		fmt.Fprintf(w, `{"event_id":"$sent%d"}`, n)
	case strings.HasSuffix(p, "/upload"):
		fmt.Fprint(w, `{"content_uri":"mxc://reddit.com/up1"}`)
	case strings.HasSuffix(p, "/createRoom"):
		fmt.Fprint(w, `{"room_id":"!made:reddit.com"}`)
	default:
		fmt.Fprint(w, `{}`)
	}
}

func (f *fake) asked(part string) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	n := 0
	for _, l := range f.log {
		if strings.Contains(l, part) {
			n++
		}
	}
	return n
}

// rig: a helper on the stand-in; its events come out of `next`.
type rig struct {
	*app
	f     *fake
	t     *testing.T
	lines chan event
	texts chan func()
}

func newRig(t *testing.T) *rig {
	f := &fake{t: t, signed: map[string]bool{}, syncs: make(chan string, 8)}
	srv := httptest.NewServer(f)
	a := newApp(t.TempDir())
	a.site, a.hs = srv.URL, srv.URL
	pr, pw := io.Pipe()
	outMu.Lock()
	out = bufio.NewWriter(pw)
	outMu.Unlock()
	r := &rig{app: a, f: f, t: t, lines: make(chan event, 1000), texts: make(chan func(), 10)}
	go func() {
		sc := bufio.NewScanner(pr)
		for sc.Scan() {
			var e event
			_ = json.Unmarshal(sc.Bytes(), &e)
			r.lines <- e
		}
	}()
	go func() {
		for send := range r.texts {
			send()
		}
	}()
	t.Cleanup(func() { a.stopSync(); srv.CloseClientConnections(); srv.Close() })
	return r
}

func (r *rig) cmd(line string) {
	r.t.Helper()
	var c command
	if err := json.Unmarshal([]byte(line), &c); err != nil {
		r.t.Fatal(err)
	}
	r.do(c, r.texts)
}

// until: the next event that fits, and all that came before it.
func (r *rig) until(what string, fits func(event) bool) (event, []event) {
	r.t.Helper()
	var before []event
	for {
		select {
		case e := <-r.lines:
			if fits(e) {
				return e, before
			}
			before = append(before, e)
		case <-time.After(5 * time.Second):
			r.t.Fatalf("no %s; had %v", what, before)
		}
	}
}

func is(kind string, kv ...string) func(event) bool {
	return func(e event) bool {
		if e["ev"] != kind {
			return false
		}
		for i := 0; i < len(kv); i += 2 {
			if fmt.Sprint(e[kv[i]]) != kv[i+1] {
				return false
			}
		}
		return true
	}
}

func (r *rig) signIn() {
	r.t.Helper()
	r.cmd(`{"cmd":"token","value":"Cookie: csrf=1; reddit_session=good-and-long-enough; token_v2=old"}`)
	e, _ := r.until("ready", is("auth", "state", "ready"))
	if e["name"] != "me" || e["id"] != me {
		r.t.Fatalf("ready as %v", e)
	}
}

func TestSignInAndList(t *testing.T) {
	r := newRig(t)
	r.cmd(`{"cmd":"start"}`)
	r.until("need_login", is("auth", "state", "need_login"))
	r.cmd(`{"cmd":"token","value":"reddit_session=expired-long-enough-cookie"}`)
	r.until("a refusal", is("error"))
	r.signIn()
	got := map[string]event{}
	for len(got) < 3 {
		e, _ := r.until("chats", is("chat"))
		if e["gone"] != true {
			got[e["id"].(string)] = e
		}
	}
	a := got["!a:reddit.com"]
	if a["title"] != "Anna" || a["unread"] != 2.0 || a["photo"] != "a:"+anna {
		t.Errorf("chat: %v", a)
	}
	if got["!old:reddit.com"]["title"] != "old friends" {
		t.Errorf("a chat beyond the first 20: %v", got["!old:reddit.com"])
	}
	if got["!req:reddit.com"]["title"] != "Bob (request)" {
		t.Errorf("request: %v", got["!req:reddit.com"])
	}
	if r.f.asked("/join ") != 0 {
		t.Error("a request was taken unasked")
	}
	st, err := os.Stat(r.sessionPath())
	if err != nil || st.Mode().Perm() != 0o600 {
		t.Errorf("session file: %v %v", st, err)
	}
	r.cmd(`{"cmd":"logout"}`)
	r.until("logged out", is("auth", "state", "logged_out"))
	if _, err := os.Stat(r.sessionPath()); err == nil {
		t.Error("the login is still on disk")
	}
	if r.f.asked("POST /_matrix/client/v3/logout") != 0 {
		t.Error("Reddit was told to sign the browser out")
	}
}

func TestHistoryToTheBeginning(t *testing.T) {
	r := newRig(t)
	r.signIn()
	r.cmd(`{"cmd":"history","chat":"!a:reddit.com","limit":2}`)
	_, evs := r.until("history", is("history_done", "chat", "!a:reddit.com"))
	var ids []string
	for _, e := range evs {
		if e["ev"] == "message" {
			ids = append(ids, e["id"].(string))
		}
	}
	if strings.Join(ids, " ") != "$2 $3" {
		t.Fatalf("newest page: %v", ids)
	}
	r.cmd(`{"cmd":"history","chat":"!a:reddit.com","before":"$2","limit":2}`)
	_, evs = r.until("older", is("history_done"))
	if !anyOf(evs, is("message", "id", "$1", "from", "Anna")) {
		t.Fatalf("older page: %v", evs)
	}
	r.cmd(`{"cmd":"history","chat":"!a:reddit.com","before":"$1","limit":2}`)
	_, evs = r.until("the beginning", is("history_done"))
	if anyOf(evs, is("message")) {
		t.Fatalf("before the beginning: %v", evs)
	}
	// that Anna once left does not make her gone now
	r.mu.Lock()
	defer r.mu.Unlock()
	if !r.rooms["!a:reddit.com"].members[anna] {
		t.Error("an old event changed who is here")
	}
}

func anyOf(evs []event, fits func(event) bool) bool {
	for _, e := range evs {
		if fits(e) {
			return true
		}
	}
	return false
}

func TestLive(t *testing.T) {
	r := newRig(t)
	r.signIn()
	r.f.syncs <- `{"next_batch":"s2","rooms":{"join":{"!a:reddit.com":{"timeline":{"events":[` + mxMsg("$4", anna, "hi", 4000) +
		`,{"type":"com.reddit.profile","event_id":"$p","sender":"` + systemUser + `","content":{"username":"anna_r","icon_url":"https://i.redd.it/a.png","m.relates_to":{"event_id":"$4"}}}` +
		`,{"type":"m.reaction","event_id":"$k","sender":"` + anna + `","content":{"m.relates_to":{"rel_type":"m.annotation","event_id":"$4","key":"mxc://reddit.com/snoo1"}}}` +
		`,{"type":"m.room.message","event_id":"$5","sender":"` + anna + `","origin_server_ts":5000,"content":{"msgtype":"m.image","body":"x.gif","url":"mxc://reddit.com/g1","info":{"w":10,"h":20,"mimetype":"image/gif"},"m.relates_to":{"rel_type":"m.thread","event_id":"$3","m.in_reply_to":{"event_id":"$4"}}}}` +
		`]},"unread_notifications":{"notification_count":1},"ephemeral":{"events":[{"type":"m.typing","content":{"user_ids":["` + anna + `"]}}]}}}}}`
	e, _ := r.until("the message", is("message", "id", "$4"))
	if e["notify"] != "text" || e["mine"] != false {
		t.Errorf("message: %v", e)
	}
	r.until("picture of Anna", is("avatar", "sender", anna))
	e, _ = r.until("reaction", is("reactions", "message", "$4"))
	if fmt.Sprint(e["reactions"]) != "[map[count:1 emoji:custom:mxc://reddit.com/snoo1 mine:false]]" {
		t.Errorf("reaction: %v", e)
	}
	e, _ = r.until("the GIF", is("message", "id", "$5"))
	if e["reply_to"] != "$4" || e["text"] != "" || e["media"].(map[string]any)["kind"] != "gif" {
		t.Errorf("gif: %v", e)
	}
	r.until("typing", is("action", "who", "anna_r"))
	r.cmd(`{"cmd":"download","file":"u:mxc://reddit.com/g1"}`)
	e, _ = r.until("file", is("file"))
	if b, _ := os.ReadFile(e["path"].(string)); string(b) != "PNG /_matrix/media/v3/download/reddit.com/g1" {
		t.Errorf("file: %q", b)
	}
	// taken back
	r.f.syncs <- `{"next_batch":"s3","rooms":{"join":{"!a:reddit.com":{"timeline":{"events":[{"type":"m.room.redaction","event_id":"$d","redacts":"$k","content":{}},{"type":"m.room.redaction","event_id":"$d2","redacts":"$5","content":{}}]}}}}}`
	e, _ = r.until("no reaction", is("reactions", "message", "$4"))
	if fmt.Sprint(e["reactions"]) != "[]" {
		t.Errorf("reaction taken back: %v", e)
	}
	r.until("deleted", is("deleted", "ids", "[$5]"))
}

func TestSending(t *testing.T) {
	r := newRig(t)
	r.signIn()
	r.cmd(`{"cmd":"send","id":"7","chat":"!a:reddit.com","text":"hello","reply_to":"$3"}`)
	e, _ := r.until("ours", is("message", "text", "hello"))
	if e["mine"] != true || e["reply_to"] != "$3" || e["status"] != "sent" {
		t.Errorf("ours: %v", e)
	}
	r.until("sent", is("sent", "for", "7"))
	if r.f.asked(`"rel_type":"m.thread"`) != 1 {
		t.Error("an answer must be in a thread")
	}
	// the server tells of it as well: not twice
	id := e["id"].(string)
	r.f.syncs <- `{"next_batch":"s2","rooms":{"join":{"!a:reddit.com":{"timeline":{"events":[` + mxMsg(id, me, "hello", 9) + `,` + mxMsg("$n", anna, "next", 9000) + `]}}}}}`
	_, evs := r.until("the next", is("message", "id", "$n"))
	if anyOf(evs, is("message", "id", id)) {
		t.Error("ours came twice")
	}
	// writing into a request takes it
	r.cmd(`{"cmd":"send","chat":"!req:reddit.com","text":"hey"}`)
	r.until("into the request", is("message", "text", "hey"))
	if r.f.asked("/join ") != 1 {
		t.Error("the request was not taken")
	}
	r.cmd(`{"cmd":"react","chat":"!a:reddit.com","message":"$3","emoji":"👍"}`)
	r.until("a refusal", is("error"))
	r.cmd(`{"cmd":"react","chat":"!a:reddit.com","message":"$3","emoji":"custom:snoo.gif"}`)
	r.until("a reaction", is("reactions", "reactions", "[map[count:1 emoji:custom:snoo.gif mine:true]]"))
	// a picture, and what is none
	png := filepath.Join(t.TempDir(), "a.png")
	os.WriteFile(png, []byte("\x89PNG\r\n\x1a\n0000"), 0o600)
	r.cmd(`{"cmd":"send_file","chat":"!a:reddit.com","path":"` + png + `","caption":"look"}`)
	r.until("a picture", func(e event) bool { return e["ev"] == "message" && e["media"] != nil })
	r.until("its words", is("message", "text", "look"))
	txt := filepath.Join(t.TempDir(), "a.txt")
	os.WriteFile(txt, []byte("words"), 0o600)
	r.cmd(`{"cmd":"send_file","id":"8","chat":"!a:reddit.com","path":"` + txt + `"}`)
	r.until("a refusal", is("error", "for", "8"))
}

func TestNewPerson(t *testing.T) {
	r := newRig(t)
	r.signIn()
	r.cmd(`{"cmd":"find","id":"f","query":"u/carol","more":true}`)
	e, _ := r.until("carol", is("found", "title", "Carol"))
	r.cmd(`{"cmd":"open_person","id":"o","user":"` + e["user"].(string) + `"}`)
	o, _ := r.until("opened", is("opened", "for", "o"))
	if r.f.asked("/createRoom") != 0 {
		t.Error("the person was told before anything was written")
	}
	chat := o["chat"].(string)
	r.cmd(`{"cmd":"send","chat":"` + chat + `","text":"hi carol"}`)
	m, _ := r.until("ours", is("message", "text", "hi carol"))
	if m["chat"] != chat || r.f.asked("/createRoom") != 1 || r.f.asked("PUT /_matrix/client/v3/rooms/%21made:reddit.com/send") != 1 {
		t.Errorf("new chat: %v %v", m, r.f.log)
	}
}

func TestTokenEnds(t *testing.T) {
	r := newRig(t)
	r.signIn()
	r.f.mu.Lock()
	r.f.token = "gone"
	r.f.mu.Unlock()
	r.cmd(`{"cmd":"send","chat":"!a:reddit.com","text":"after"}`)
	r.until("ours with a new key", is("message", "text", "after"))
}

func TestCookies(t *testing.T) {
	for in, want := range map[string]string{
		"Cookie: a=1; token_v2=x; reddit_session=abc": "a=1; reddit_session=abc",
		"eyJhbGciOiJSUzI1NiJ9.payload.signature":      "reddit_session=eyJhbGciOiJSUzI1NiJ9.payload.signature",
		"hello":                                       "",
		"a=1; b=2":                                    "",
		"reddit_session=x\r\nEvil: 1":                 "",
	} {
		got, ok := cleanCookie(in)
		if ok != (want != "") || (ok && got != want) {
			t.Errorf("%q → %q %v", in, got, ok)
		}
	}
	// a browser's own file, also while it is locked
	path := filepath.Join(t.TempDir(), "cookies.sqlite")
	db, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE moz_cookies (name TEXT, value TEXT, host TEXT, originAttributes TEXT, lastAccessed INTEGER);
INSERT INTO moz_cookies VALUES ('reddit_session','abc','.reddit.com','',7), ('token_v2','t','.reddit.com','',7), ('SID','secret','.google.com','',9)`); err != nil {
		t.Fatal(err)
	}
	c, used, err := profileCookie(path)
	if err != nil || c != "reddit_session=abc" || used != 7 {
		t.Errorf("from the browser: %q %d %v", c, used, err)
	}
}

func TestWhereFilesComeFrom(t *testing.T) {
	a := newApp(t.TempDir())
	for u, want := range map[string]bool{
		"https://i.redd.it/x.png":                    true,
		"https://matrix.redditspace.com/_matrix/x":   true,
		"https://evil.example/x":                     false,
		"https://evilredd.it/x":                      false,
		"http://i.redd.it/x":                         false,
		"https://a@i.redd.it/x":                      false,
		"file:///etc/passwd":                         false,
		"https://preview.redd.it.evil.example/x.png": false,
	} {
		if a.fetchable(u) != want {
			t.Errorf("%s: %v", u, !want)
		}
	}
	if a.mediaURL("mxc://reddit.com/../../x") != "" {
		t.Error("a bad picture address was taken")
	}
	if newRoom("x").isGone() {
		t.Error("a new room is there")
	}
}
