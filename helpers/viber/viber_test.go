package main

import (
	"bufio"
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

// What Viber's own library makes of these made-up keys, as Nova's tests
// have it.
func TestKnownValues(t *testing.T) {
	key := unhex("000102030405060708090a0b0c0d0e0f")
	s := seal(key, []byte("Viber RE synthetic message"), 0x0102030405060708)
	if hex.EncodeToString(s.text) != "76b0773a7e0ce3f4a26966ca0d77304cb3e5da4e3beed70de21f" || hex.EncodeToString(s.tag) != "7e11b8220332265cf1462d442913c10c" {
		t.Errorf("sealed: %x %x", s.text, s.tag)
	}
	k, err := groupKeyOf(0, key, bytes.Repeat([]byte{1}, 32))
	if err != nil {
		t.Fatal(err)
	}
	if _, n, got, _ := k.next(); n != 1 || hex.EncodeToString(got) != "1cef1304e3c91e61b765633e2a042e29" {
		t.Errorf("group step %d: %x", n, got)
	}
	s.text[0]++
	if _, err := s.open(key, 0x0102030405060708); !errors.Is(err, errDecrypt) {
		t.Error("a changed message was taken")
	}
	// a file is one stream with a counter: the same as in one piece
	var enc, dec bytes.Buffer
	plain := bytes.Repeat([]byte("seventeen letters"), 9000)
	mk, _, err := encryptFile(bytes.NewReader(plain), &enc)
	if err != nil {
		t.Fatal(err)
	}
	if want := seal(mk.key, plain, binary.LittleEndian.Uint64(fileNonce[:])); !bytes.Equal(want.text, enc.Bytes()) || !bytes.Equal(want.tag, mk.digest) {
		t.Error("the pieces of a file do not fit together")
	}
	if err := decryptFile(bytes.NewReader(enc.Bytes()), &dec, decodeMediaKey(mk.encode())); err != nil || !bytes.Equal(dec.Bytes(), plain) {
		t.Error("a file does not come back", err)
	}
}

func TestSessions(t *testing.T) {
	anna, own, bob := newPair(), newPreKey(), newPair()
	a, st, err := initiate(anna, bob.public, offer{7, own.key.public, own.ratchet.public})
	if err != nil {
		t.Fatal(err)
	}
	b, err := accept(bob, own, anna.public, st)
	if err != nil {
		t.Fatal(err)
	}
	pass := func(from, to *peerSession) {
		t.Helper()
		key := random(16)
		n, h, err := from.wrap(key)
		if err != nil {
			t.Fatal(err)
		}
		m, got, err := to.unwrap(h.keyHeader)
		if err != nil || !bytes.Equal(got, key) {
			t.Fatal("not read:", err)
		}
		// and through the store
		if *from, err = decodeSession(n.encode()); err != nil {
			t.Fatal(err)
		}
		if *to, err = decodeSession(m.encode()); err != nil {
			t.Fatal(err)
		}
	}
	for i := range 100 {
		if i*i%7%2 == 0 {
			pass(&a, &b)
		} else {
			pass(&b, &a)
		}
	}
	// one that was on its way while the other side went on
	key := random(16)
	a, late, _ := a.wrap(key)
	b, _, _ = b.wrap(random(16))
	if _, got, err := b.unwrap(late.keyHeader); err != nil || !bytes.Equal(got, key) {
		t.Error("a late message can't be read:", err)
	}
	if _, _, err := a.unwrap(keyHeader{epoch: a.epoch + 5, ratchet: random(32), wrapped: random(16)}); err == nil {
		t.Error("an epoch out of turn was taken")
	}
}

func TestGroupKeys(t *testing.T) {
	k := newGroupKey()
	_, late, _ := k.at(40)
	now := k
	for range 500 {
		now, _, _, _ = now.next()
	}
	back, err := decodeGroupKey(now.encode())
	if err != nil {
		t.Fatal(err)
	}
	if n, got, err := back.at(40); err != nil || !bytes.Equal(got, late) || n.count() != 500 {
		t.Error("late:", err)
	}
	ahead, _, _ := k.at(10)
	if ahead.merge(k).count() != 10 || k.merge(ahead).count() != 10 {
		t.Error("an older copy moved the chain")
	}
	_, old, _ := k.at(3)
	fresh := newGroupKey()
	m := k.merge(fresh)
	if _, _, err := m.open(3, func(key []byte) ([]byte, error) {
		if bytes.Equal(key, old) {
			return key, nil
		}
		return nil, errDecrypt
	}); err != nil {
		t.Error("the replaced chain is gone:", err)
	}
	if !bytes.Equal(m.merge(k).secret(), fresh.secret()) {
		t.Error("the replaced chain came back")
	}
	if _, _, err := k.at(1_000_000); !errors.Is(err, errDecrypt) {
		t.Error("a step far ahead was taken")
	}
}

func TestWhatOthersSend(t *testing.T) {
	file := func(media int, info string) content {
		return decodeMessage(&wire{media: media, info: "{" + info + `,"_ios_send_origin":0}`, download: "abc", bucket: "b"}).c
	}
	card := `[{"Columns":6,"Rows":4,"BgMedia":"https://a.example/big.jpg","ActionBody":"https://example.com/page"},
		{"Columns":6,"Rows":1,"Text":"<b>Title &amp; more</b>","Action":{"parameters":{"url":"https://example.com/page"}}},
		{"Columns":6,"Rows":1,"Text":"<font color='#777'>example.com</font>"}, 5]`
	bot := `{"pa_message_data":{"type":"rich_media","rich_media":{"Buttons":[{"ActionBody":"https://example.com/a","Image":"https://a.example/i.jpg","Silent":true},
		{"Text":"<font size=12><b>Title</b></font>","ActionBody":"https://example.com/a"}]},"alt_text":"https://example.com/a","min_api_version":2}}`
	gif := `{"Type":"image","URL":"https://media.giphy.com/a/giphy.gif?x=1","ClientInnerMessageType":"expressionPanelGif","ThumbnailWidth":200,"ThumbnailHeight":100}`
	for _, c := range []struct {
		what string
		got  content
		kind string
		want string // text, w, h, ms, file name
	}{
		{"words in brackets", decodeMessage(&wire{text: "(smiley) @Anna (heart) (not one)"}).c, "text", "😃 @Anna ❤️ (not one) 0 0 0 "},
		{"broken metadata", decodeMessage(&wire{text: "hi", info: `{"quote":{"token":"5","memberID":"anna"},"edit":3,"textMetaInfo":[{"start":0}]}`}).c, "text", "hi 0 0 0 "},
		{"no JSON", decodeMessage(&wire{text: "hi", info: "not json"}).c, "text", "hi 0 0 0 "},
		{"a photo of Android", file(1, `"fileInfo":{"ContentType":"PIC","Duration":0,"FileExt":"jpg","FileHash":"h","FileName":"a.jpg","FileSize":5,"mediaInfo":{"Height":4,"MediaType":"image","Width":3},"OrigSize":5}`), "photo", " 3 4 0 a.jpg"},
		{"a photo of iOS", file(1, `"fileInfo":{"FileName":"a","Type":"unknown","mediaInfo":{"ios_origin":"photo","Height":4,"MediaType":"image","Width":3}}`), "photo", " 3 4 0 a"},
		{"a voice of Android", file(10, `"audio_ptt":{"duration":2591,"bars_info":"1,2,99"},"fileInfo":{"ContentType":"FILE","Duration":0,"FileExt":"m4a","FileName":"v.m4a","FileSize":5}`), "voice", " 0 0 2591 v.m4a"},
		{"a voice of iOS", file(10, `"fileInfo":{"ContentType":"m4a","Type":"unknown","FileSize":5,"FileExt":"m4a","FileName":"v"},"audio_ptt":{"bars_info":"","duration":2235,"pitch":0}`), "voice", " 0 0 2235 v"},
		{"an old voice", decodeMessage(&wire{media: 2, download: "a", duration: 7}).c, "voice", " 0 0 7000 "},
		{"a file", file(10, `"fileInfo":{"ContentType":"FILE","Duration":0,"FileExt":"json","FileName":"a.json","FileSize":5}`), "file", " 0 0 0 a.json"},
		{"a round video", file(3, `"fileInfo":{"ContentType":"FILE","Duration":9497,"FileExt":"vptt","FileName":"n.vptt","FileSize":5,"mediaInfo":{"Height":800,"MediaType":"video","Width":600}},"ivmInfo":{"shape":"circle"}`), "round", " 600 800 9497 n.vptt"},
		{"a video of iOS", file(3, `"fileInfo":{"Type":"unknown","FileSize":5,"mediaInfo":{"ios_origin":"video","Height":1920,"MediaType":"video","Width":1080},"FileName":"v"}`), "video", " 1080 1920 0 v"},
		{"a sticker", decodeMessage(&wire{media: 4, object: 24306}).c, "sticker", " 0 0 0 "},
		{"a card", decodeMessage(&wire{media: 7, text: card}).c, "text", "Title & more\nexample.com\nhttps://example.com/page 0 0 0 "},
		{"a card of a bot", decodeMessage(&wire{media: 12, info: bot}).c, "text", "Title\nhttps://example.com/a 0 0 0 "},
		{"a GIF", decodeMessage(&wire{media: 8, info: gif}).c, "gif", " 200 100 0 "},
		{"the future", decodeMessage(&wire{media: 77, text: "x"}).c, "unsupported", "x 0 0 0 "},
	} {
		name := ""
		if c.got.File != nil {
			name = c.got.File.Name
		}
		if got := fmt.Sprintf("%s %d %d %d %s", c.got.Text, c.got.W, c.got.H, c.got.Ms, name); c.got.Kind != c.kind || got != c.want {
			t.Errorf("%s: %s %q, not %s %q", c.what, c.got.Kind, got, c.kind, c.want)
		}
	}
	if x := decodeMessage(&wire{text: "x", info: `{"edit":{"token":18446744073709551615}}`}); x.what != "edit" || x.token != -1 {
		t.Errorf("a token above the signed ones: %+v", x)
	}
	p := decodeMessage(&wire{clientMedia: 105, text: "Which?", info: `{"poll":{"type":"poll","tokens":[6316639272534721643,"6316639272534721644"],"multiple":false,"groupID":"5"}}`}).c
	if p.Kind != "poll" || len(p.Options) != 2 || p.Options[1].Token != 6316639272534721644 {
		t.Errorf("a poll: %+v", p)
	}
	text, ms := unshort("(smiley) @Anna (heart)", []mention{{9, 14, "a"}})
	if u := []rune(text); units(string(u[:2])) != ms[0].Start || ms[0].End-ms[0].Start != 5 {
		t.Errorf("mentions moved to %v in %q", ms, text)
	}
}

func TestOurOwnComeBack(t *testing.T) {
	e := encoder{"me=="}
	key := (&mediaKey{random(16), random(16), 1}).encode()
	f := &remoteFile{Object: 7, Key: key, Name: "a.jpg", Size: 1234, Kind: filePhoto, Hash: "h"}
	for _, c := range []content{
		{Kind: "text", Text: "hello @Anna and @all", Mentions: []mention{{6, 11, "anna"}, {16, 20, ""}}},
		{Kind: "text", Text: "yes", Quote: &quote{Token: 77, Sender: "anna", Text: "question"}},
		{Kind: "photo", Text: "cap", W: 8, H: 6, File: f},
		{Kind: "video", Text: "cap", W: 8, H: 6, Ms: 4200, File: &remoteFile{Key: key, ThumbKey: key, Name: "a.mp4", Kind: fileVideo}},
		{Kind: "file", File: &remoteFile{Key: key, Name: "a.pdf", Size: 3}},
		{Kind: "gif", W: 8, H: 6, File: &remoteFile{Key: key, Name: "a.gif"}},
	} {
		w, err := e.message(c, nil, 88, 1000)
		if err != nil {
			t.Fatal(err)
		}
		if got := decodeMessage(w); !reflect.DeepEqual(got.c, c) || got.resent != 88 || got.resentTime != 1000 {
			t.Errorf("%+v\ncame back as %+v", c, got)
		}
	}
	for _, emoji := range []string{"💜", "👍", "🦊", ""} {
		if a := decodeMessage(e.reaction(&quote{Token: 77, Text: "hi"}, emoji, "😮")); a.what != "react" || a.token != 77 || a.emoji != emoji {
			t.Errorf("%q came back as %+v", emoji, a)
		}
	}
	if a := decodeMessage(e.edit(77, "new", nil)); a.what != "edit" || a.token != 77 || a.text != "new" {
		t.Errorf("edit: %+v", a)
	}
}

// A stand-in for Viber: its server, the phone of this account and Anna's.

const (
	meID   = "MeMeMeMeMeMeMeMeMeMeMg=="
	annaID = "AnnaAnnaAnnaAnnaAnnaAg=="
	bobID  = "BobbBobbBobbBobbBobbBg=="
	family = int64(5000000000000000001)
)

// device: of a person, with its session with the computer under test.
type device struct {
	member   string
	id       uint32
	identity keyPair
	own      preKey
	s        *peerSession
}

type viber struct {
	t    *testing.T
	ln   net.Listener
	cred []credentials // who may log in

	mu       sync.Mutex
	c        net.Conn
	rec      *records
	client   uint32
	logins   int
	model    string
	reply    []byte // what follows the status in the answer to a login
	refuse   int
	status   []int // of the next messages
	drop     int   // so many messages get lost with their connection
	seen     map[uint32]int
	devices  []*device
	group    *groupKey
	lastID   int64
	log      []frame
	directs  []*wire
	groups   []*wire
	answers  map[int]func(frame) *frame
	noSay    bool
	phoneIDs *device
	news     chan struct{}
}

func newViber(t *testing.T, cred ...credentials) *viber {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	v := &viber{t: t, ln: ln, cred: cred, seen: map[uint32]int{}, answers: map[int]func(frame) *frame{}, news: make(chan struct{}, 1)}
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go v.serve(c)
		}
	}()
	t.Cleanup(func() { ln.Close(); v.cut() })
	return v
}

func (v *viber) cut() {
	v.mu.Lock()
	defer v.mu.Unlock()
	if v.c != nil {
		v.c.Close()
	}
}

func envelope(client uint32, f frame) []byte {
	return (&writer{}).u32(0x80030000).u32(client).u16(f.kind).u32(0).u32(0).raw(f.body).b
}

func (v *viber) serve(c net.Conn) {
	defer c.Close()
	in := bufio.NewReader(c)
	say := func(f frame) {
		b := envelope(0, f)
		_, _ = c.Write(append(binary.LittleEndian.AppendUint16(nil, uint16(len(b)+2)), b...))
	}
	step := func() (frame, bool) {
		b, err := readRecord(in)
		if err != nil {
			return frame{}, false
		}
		r := &reader{b: b[2:]}
		r.u32()
		if r.u32() != 0x8003fffc {
			v.t.Error("an envelope of whom?")
		}
		f := frame{kind: r.u16()}
		r.skip(8)
		f.body = r.b
		return f, r.err == nil
	}
	hello, ok := step()
	if !ok {
		return
	}
	udid := hello.body[4:24]
	i := slices.IndexFunc(v.cred, func(c credentials) bool { return c.udid == nil || bytes.Equal(c.udid, udid) })
	if i < 0 {
		say(newFrame(2, func(w *writer) { w.u32(0).u16(600).u16(3) }))
		return
	}
	cred := v.cred[i]
	cred.udid = udid
	nonce := random(32)
	say(newFrame(msgChallenge, func(w *writer) { w.u32(0).raw(nonce) }))
	answer, ok := step()
	if !ok {
		return
	}
	keys := channelKeysOf(cred, nonce)
	r := &reader{b: answer.body}
	r.skip(27)
	if !bytes.Equal(r.raw(32), keys.proof) {
		say(newFrame(2, func(w *writer) { w.u32(0).u16(600).u16(3) }))
		return
	}
	r.skip(2)
	r.str()
	r.str()
	r.str()
	r.skip(3)
	r.str()
	model := r.str()
	say(frame{kind: msgAccepted})
	v.mu.Lock()
	keys.send, keys.recv, keys.sendMAC, keys.recvMAC = keys.recv, keys.send, keys.recvMAC, keys.sendMAC
	v.logins++
	v.model = model
	v.c, v.rec, v.client = c, &records{keys: keys}, 0x1000+uint32(v.logins)
	client, refuse, more, rec := v.client, v.refuse, v.reply, v.rec
	v.mu.Unlock()
	v.say(newFrame(msgLoginReply, func(w *writer) { w.u32(client).u16(600).u16(refuse).raw(more) }))
	if refuse != 0 {
		return
	}
	for {
		b, err := readRecord(in)
		if err != nil {
			return
		}
		p, err := rec.open(b)
		if err != nil {
			v.t.Error("a record:", err)
			return
		}
		r := &reader{b: p}
		if r.u32() != client || r.u32() != 0x8003fffc {
			v.t.Error("an envelope of another connection")
		}
		f := frame{kind: r.u16()}
		r.skip(8)
		f.body = r.b
		v.take(f)
	}
}

func (v *viber) say(f frame) {
	v.mu.Lock()
	defer v.mu.Unlock()
	if v.c != nil {
		_, _ = v.c.Write(v.rec.seal(envelope(v.client, f)))
	}
}

// token: a new id for a message, which has the time in it.
func (v *viber) token() int64 {
	v.mu.Lock()
	defer v.mu.Unlock()
	v.lastID++
	return (time.Now().UnixMilli()-tokenEpoch)<<22 | v.lastID
}

func (v *viber) take(f frame) {
	v.mu.Lock()
	v.log = append(v.log, f)
	special := v.answers[f.kind]
	v.mu.Unlock()
	defer func() {
		select {
		case v.news <- struct{}{}:
		default:
		}
	}()
	if special != nil {
		if a := special(f); a != nil {
			v.say(*a)
		}
		return
	}
	r := &reader{b: f.body}
	switch f.kind {
	case 6:
		v.say(newFrame(msgAlive, func(w *writer) { w.i64(time.Now().UnixMilli()).i64(0) }))
	case 449:
		v.say(sGroups(true, []person{{member: annaID, name: "Anna", phone: "491234567", encrypted: "e-anna", photo: "ph1"}}, nil,
			[]recoveredGroup{{family, "", "", true, []groupMember{{id: annaID}, {id: meID, admin: true}}}}))
	case 412:
		r.skip(20)
		ids := list(r, 2, r.str)
		r.u8()
		all := []person{{annaID, "e-anna", "491234567", "Anna", "ph1"}, {meID, "e-me", "15551234567", "Me", ""}, {bobID, "e-bob", "4412345678", "Bob", ""}}
		var found []person
		for _, p := range all {
			if slices.Contains(ids, p.member) || slices.Contains(ids, "+"+p.phone) {
				found = append(found, p)
			}
		}
		v.say(sLookup(r.u32(), found))
	case 320:
		member := r.str()
		known := list(r, 4, r.u32)
		v.mu.Lock()
		p := &peerKeys{status: 1, member: member, identity: make([]byte, 32)}
		for _, d := range v.devices {
			if d.member == member {
				p.status, p.identity = 0, d.identity.public
				if !slices.Contains(known, d.id) {
					p.offers = append(p.offers, offer{d.id, d.own.key.public, d.own.ratchet.public})
				}
			}
		}
		for _, id := range known {
			if !slices.ContainsFunc(v.devices, func(d *device) bool { return d.id == id }) {
				p.removed = append(p.removed, id)
			}
		}
		v.mu.Unlock()
		v.say(sPeerKeys(p))
	case 303:
		member, seq, identity, starts, err := readStarts(f.body)
		if err != nil {
			v.t.Error("starts:", err)
		}
		v.mu.Lock()
		for _, st := range starts {
			for _, d := range v.devices {
				if d.member == member && d.id == st.id {
					s, err := accept(d.identity, d.own, identity, st)
					if err != nil {
						v.t.Error("a session:", err)
					}
					d.s = &s
				}
			}
		}
		v.mu.Unlock()
		token := v.token()
		v.say(newFrame(msgSessionsUp, func(w *writer) { w.u32(seq).u32(0).i64(token).u16(0) }))
	case 302:
		m, err := readSentDirect(f.body)
		if err != nil {
			v.t.Error("a message:", err)
			return
		}
		if v.lost(m.seq) {
			return
		}
		v.mu.Lock()
		for i, h := range append(slices.Clone(m.theirs), m.own...) {
			for _, d := range v.devices {
				if d.id != h.id || d.s == nil {
					continue
				}
				s, key, err := d.s.unwrap(h.keyHeader)
				if err != nil {
					v.t.Error("the key of a message:", err)
					continue
				}
				d.s = &s
				plain, err := m.body.open(key, dataNonce)
				if err != nil {
					v.t.Error("a message:", err)
					continue
				}
				w, err := decodeBody(plain, m.w)
				if err != nil {
					v.t.Error("a message:", err)
					continue
				}
				if len(m.thumb.text) > 0 {
					w.thumb, _ = m.thumb.open(key, dataNonce)
				}
				if i == 0 {
					v.directs = append(v.directs, w)
				}
			}
		}
		v.mu.Unlock()
		v.took(m.seq)
	case 311:
		m, err := readSentGroup(f.body)
		if err != nil {
			v.t.Error("a group message:", err)
			return
		}
		if v.lost(m.seq) {
			return
		}
		v.mu.Lock()
		in := groupIn{client: v.client, iv: m.iv, count: m.count, around: m.w, body: m.body, thumb: m.thumb}
		k, w, err := in.open(v.group)
		if err != nil {
			v.t.Error("a group message:", err)
		} else {
			v.group = k
			v.groups = append(v.groups, w)
		}
		v.mu.Unlock()
		v.took(m.seq)
	case 104:
		r.skip(20)
		id := r.i64()
		v.say(sGroupInfo(&groupInfo{seq: r.u32(), id: id, name: "", encrypted: true, members: []groupMember{{annaID, false, "Anna", "ph1"}}}))
	case 392:
		v.giveKey("Family", 0)
	case 158:
		r.skip(20)
		all := list(r, 2, r.str)
		seq := r.u32()
		v.say(newFrame(msgPresence, func(w *writer) {
			w.raw(make([]byte, 20)).u16(len(all))
			for _, m := range all {
				w.str(m).u8(1).i64(0)
			}
			w.u32(seq)
		}))
	case 163:
		v.say(newFrame(msgReadReply, nil))
	case 129:
		v.say(newFrame(msgGroupReadDone, nil))
	case 360:
		r.skip(20)
		seq := r.u32()
		r.str()
		r.i64()
		token := r.i64()
		v.say(newFrame(msgDeletionReply, func(w *writer) { w.raw(make([]byte, 20)).u32(seq).i64(token).u8(0) }))
	case 335:
		r.skip(20)
		r.str()
		token := r.i64()
		r.i64()
		seq := r.u32()
		v.say(newFrame(msgReactionReply, func(w *writer) { w.i64(token).u32(seq).u32(0) }))
	case 834:
		seq := r.u32()
		v.say(newFrame(msgPass, func(w *writer) { w.u8(0).u32(seq).str("pass").i64(time.Now().Add(time.Hour).UnixMilli()) }))
	}
}

// lost: the connection breaks before the server says that it has a message.
func (v *viber) lost(seq uint32) bool {
	v.mu.Lock()
	defer v.mu.Unlock()
	v.seen[seq]++
	if v.drop > 0 {
		v.drop--
		v.c.Close()
		return true
	}
	return false
}

func (v *viber) took(seq uint32) {
	token, status := v.token(), 1
	v.mu.Lock()
	if len(v.status) > 0 {
		status, v.status = v.status[0], v.status[1:]
	}
	v.mu.Unlock()
	if status != 1 {
		token = 0
	}
	v.say(sSendReply(seq, token, status))
}

// from sends a message of a device to the computer.
func (v *viber) from(d *device, chat string, w *wire, token int64) int64 {
	v.t.Helper()
	if token == 0 {
		token = v.token()
	}
	key := random(16)
	v.mu.Lock()
	s, h, err := d.s.wrap(key)
	d.s = &s
	v.mu.Unlock()
	if err != nil {
		v.t.Fatal(err)
	}
	flags := uint32(0)
	if d.member == meID {
		flags = fromOwnDevice
	}
	thumb := noPart
	if len(w.thumb) > 0 {
		thumb = seal(key, w.thumb, dataNonce)
	}
	v.say(sDirect(token, chat, "Anna", d.id, flags, time.Now().UnixMilli(), 0, w, h.keyHeader, seal(key, encodeBody(w, 0), dataNonce), thumb))
	return token
}

func (v *viber) inGroup(sender string, w *wire) int64 {
	v.t.Helper()
	token := v.token()
	v.mu.Lock()
	k, n, key, err := v.group.next()
	v.group = k
	v.mu.Unlock()
	if err != nil {
		v.t.Fatal(err)
	}
	v.say(sGroup(77, sender, token, family, time.Now().UnixMilli(), "Anna", 0, 5, n, 0, w, seal(key, encodeBody(w, 0), groupNonce(77, 5)), noPart))
	return token
}

// giveKey: the phone gives the computer the group's key.
func (v *viber) giveKey(name string, kind uint32) {
	if kind == 0 {
		kind = groupKeyBack
	}
	v.mu.Lock()
	phone := v.devices[1]
	if phone.s == nil {
		v.mu.Unlock()
		return // asked for before there is a session: again on the next need
	}
	body, heads, moved, err := sealSecret(v.group, name, map[string][]peerSession{meID: {*phone.s}})
	if err == nil {
		phone.s = &moved[meID][0]
	}
	count := v.group.count()
	v.mu.Unlock()
	if err != nil {
		v.t.Error(err)
		return
	}
	v.say(sChange(&groupChange{group: family, token: v.token(), at: time.Now().UnixMilli(), kind: kind, actor: meID, name: "",
		secret: &groupSecret{phone.id, count, heads[meID][0].keyHeader, body}}))
}

// said waits until the computer has sent n messages of a kind.
func (v *viber) said(kind, n int) []frame {
	v.t.Helper()
	end := time.After(5 * time.Second)
	for {
		var out []frame
		v.mu.Lock()
		for _, f := range v.log {
			if f.kind == kind {
				out = append(out, f)
			}
		}
		v.mu.Unlock()
		if len(out) >= n {
			return out
		}
		select {
		case <-v.news:
		case <-time.After(20 * time.Millisecond):
		case <-end:
			v.t.Fatalf("%d messages %d, not %d", len(out), kind, n)
		}
	}
}

type rig struct {
	*app
	v     *viber
	t     *testing.T
	lines chan event
	anna  *device
	phone *device
}

func watch(t *testing.T) chan event {
	pr, pw := io.Pipe()
	outMu.Lock()
	out = bufio.NewWriter(pw)
	outMu.Unlock()
	lines := make(chan event, 4000)
	go func() {
		sc := bufio.NewScanner(pr)
		sc.Buffer(nil, 1<<20)
		for sc.Scan() {
			var e event
			_ = json.Unmarshal(sc.Bytes(), &e)
			lines <- e
		}
	}()
	return lines
}

func newRig(t *testing.T) *rig {
	a, err := newApp(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	udid, key, identity, fallback := random(20), random(32), newPair(), newPreKey()
	v := newViber(t, credentials{udid, key, meID})
	r := &rig{app: a, v: v, t: t, lines: watch(t)}
	r.anna = &device{member: annaID, id: 101, identity: newPair(), own: newPreKey()}
	r.phone = &device{member: meID, id: 201, identity: identity, own: newPreKey()}
	v.devices = []*device{r.anna, r.phone}
	v.group = newGroupKey()
	a.servers, a.pauses = []string{v.ln.Addr().String()}, []time.Duration{20 * time.Millisecond}
	a.askedPhone = true // no test but its own is about the older chats
	acc := &account{UDID: udid, Key: key, Member: meID, Identity: identity.private, Fallback: fallback.key.private, FallbackR: fallback.ratchet.private, Phone: "+15551234567"}
	if err := a.store.do(func(x *tx) error { return errors.Join(x.setMeta("account", toJSON(acc)), x.setMeta("member", meID)) }); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		a.mu.Lock()
		stop := a.stop
		a.mu.Unlock()
		if stop != nil {
			stop()
		}
	})
	return r
}

func (r *rig) cmd(line string, args ...any) {
	r.t.Helper()
	var c command
	if err := json.Unmarshal([]byte(fmt.Sprintf(line, args...)), &c); err != nil {
		r.t.Fatal(err)
	}
	r.do(c)
}

// until: the next event that fits, and all that came before it.
func until(t *testing.T, lines chan event, what string, fits func(event) bool) (event, []event) {
	t.Helper()
	var before []event
	for {
		select {
		case e := <-lines:
			if fits(e) {
				return e, before
			}
			before = append(before, e)
		case <-time.After(6 * time.Second):
			t.Fatalf("no %s; had %v", what, before)
		}
	}
}

func (r *rig) until(what string, fits func(event) bool) (event, []event) {
	r.t.Helper()
	return until(r.t, r.lines, what, fits)
}

func is(kind string, kv ...any) func(event) bool {
	return func(e event) bool {
		if e["ev"] != kind {
			return false
		}
		for i := 0; i < len(kv); i += 2 {
			if fmt.Sprint(e[kv[i].(string)]) != fmt.Sprint(kv[i+1]) {
				return false
			}
		}
		return true
	}
}

// up: signed in, with sessions with the phone.
func (r *rig) up() {
	r.t.Helper()
	r.cmd(`{"cmd":"start"}`)
	r.until("ready", is("auth", "state", "ready"))
	r.v.said(303, 1)
	r.until("the group", is("chat", "id", groupID(family), "title", "a Viber group"))
}

func TestMessagesBothWays(t *testing.T) {
	r := newRig(t)
	r.up()
	// the first message to Anna needs a session first
	r.cmd(`{"cmd":"send","id":"7","chat":%q,"text":"hello"}`, annaID)
	e, _ := r.until("ours at once", is("message", "text", "hello"))
	if e["status"] != "sending" || e["mine"] != true {
		t.Errorf("ours: %v", e)
	}
	tmp := e["id"]
	e, _ = r.until("ours sent", is("message", "replaces", tmp))
	id := e["id"].(string)
	if e["status"] != "sent" || e["text"] != "hello" {
		t.Errorf("sent: %v", e)
	}
	r.until("sent", is("sent", "for", "7", "message", id))
	if w := r.v.directs[0]; w.text != "hello" {
		t.Errorf("Anna got %+v", w)
	}
	r.v.say(newFrame(msgReceipt, func(w *writer) { w.raw(make([]byte, 20)).i64(atoi(id)).i64(1).u32(0).u32(0) }))
	r.until("delivered", is("status", "ids", "["+id+"]", "status", "delivered"))
	r.v.say(newFrame(msgReceipt, func(w *writer) { w.raw(make([]byte, 20)).i64(atoi(id)).i64(1).u32(0).u32(64) }))
	r.until("read", is("status", "ids", "["+id+"]", "status", "read"))

	// an answer, and what follows it
	q := toJSON(obj{"quote": obj{"token": id, "type": 0, "memberID": meID, "text": "hello"}})
	token := r.v.from(r.anna, annaID, &wire{text: "hi (heart)", info: q}, 0)
	e, _ = r.until("the answer", is("message", "id", token))
	if e["text"] != "hi ❤️" || e["from"] != "Anna" || e["reply_to"] != id || e["notify"] != "text" || e["mine"] != false {
		t.Errorf("the answer: %v", e)
	}
	r.v.said(76, 1)
	// the same once more, as after a lost connection
	r.v.from(r.anna, annaID, &wire{text: "hi (heart)", info: q}, token)
	r.v.from(r.anna, annaID, &wire{text: "hi there", info: toJSON(obj{"edit": obj{"token": token}})}, 0)
	e, before := r.until("the edit", is("message", "id", token, "text", "hi there"))
	if e["edited"] != true || anyOf(before, is("message", "id", token)) {
		t.Errorf("the edit: %v after %v", e, before)
	}
	r.v.from(r.anna, annaID, encoder{annaID}.reaction(&quote{Token: atoi(id), Sender: meID, Text: "hello"}, "👍", ""), 0)
	r.until("a reaction", is("reactions", "message", id, "reactions", "[map[count:1 emoji:👍 mine:false]]"))

	// what the phone sends to Anna shows up here
	token2 := r.v.from(r.phone, annaID, &wire{text: "from the phone"}, 0)
	e, _ = r.until("from the phone", is("message", "id", token2))
	if e["mine"] != true || e["chat"] != annaID || e["status"] != "sent" || e["notify"] != nil {
		t.Errorf("from the phone: %v", e)
	}

	r.cmd(`{"cmd":"react","chat":%q,"message":"%d","emoji":"😄"}`, annaID, token)
	r.until("ours", is("reactions", "message", token, "reactions", "[map[count:1 emoji:😄 mine:true]]"))
	r.cmd(`{"cmd":"edit","chat":%q,"message":%q,"text":"hello!"}`, annaID, id)
	r.until("our edit", is("message", "id", id, "text", "hello!", "edited", true))
	r.cmd(`{"cmd":"edit","id":"9","chat":%q,"message":"%d","text":"not mine"}`, annaID, token)
	r.until("a refusal", is("error", "for", "9"))
	r.cmd(`{"cmd":"delete","chat":%q,"message":%q}`, annaID, id)
	r.until("deleted", is("deleted", "ids", "["+id+"]"))
	r.v.said(360, 1)
	r.v.say(newFrame(msgDeletion, func(w *writer) { w.raw(make([]byte, 20)).str(annaID).i64(0).i64(token).u16(0) }))
	r.until("deleted by Anna", is("deleted", "ids", fmt.Sprintf("[%d]", token)))
	r.v.said(363, 1)
	last := r.v.directs[len(r.v.directs)-2:]
	if a, b := decodeMessage(last[0]), decodeMessage(last[1]); a.emoji != "😄" || a.token != token || b.what != "edit" || b.text != "hello!" {
		t.Errorf("Anna got %+v and %+v", a, b)
	}

	r.cmd(`{"cmd":"history","id":"h","chat":%q,"limit":10}`, annaID)
	_, all := r.until("history", is("history_done", "for", "h"))
	all = slices.DeleteFunc(all, func(e event) bool { return e["for"] != "h" })
	if len(all) != 1 || all[0]["id"] != fmt.Sprint(token2) {
		t.Errorf("history: %v", all)
	}
}

func atoi(s string) (n int64) { _, _ = fmt.Sscan(s, &n); return n }

func anyOf(evs []event, fits func(event) bool) bool { return slices.ContainsFunc(evs, fits) }

func TestUnread(t *testing.T) {
	r := newRig(t)
	r.up()
	r.cmd(`{"cmd":"send","chat":%q,"text":"hello"}`, annaID)
	r.until("sent", is("message", "status", "sent"))
	r.v.from(r.anna, annaID, &wire{text: "one"}, 0)
	two := r.v.from(r.anna, annaID, &wire{text: "two"}, 0)
	r.until("two unread", is("chat", "id", annaID, "unread", 2))
	r.cmd(`{"cmd":"read","chat":%q,"message":"%d"}`, annaID, two)
	r.until("none unread", is("chat", "id", annaID, "unread", 0))
	b := r.v.said(163, 1)[0].body
	x := &reader{b: b}
	x.skip(20)
	if m, tok := x.str(), x.i64(); m != annaID || tok != two {
		t.Errorf("read: %s %d", m, tok)
	}
	// read on the phone
	three := r.v.from(r.anna, annaID, &wire{text: "three"}, 0)
	r.until("one unread", is("chat", "id", annaID, "unread", 1))
	r.v.say(newFrame(msgChatRead, func(w *writer) { w.raw(make([]byte, 20)).str(annaID).i64(three).u32(1) }))
	r.until("none unread", is("chat", "id", annaID, "unread", 0))
	r.v.said(165, 1)
}

func TestGroup(t *testing.T) {
	r := newRig(t)
	r.up()
	// the key was asked for before the phone had a session with this computer
	r.v.giveKey("Family", 0)
	r.until("its name", is("chat", "id", groupID(family), "title", "Family"))
	token := r.v.inGroup(annaID, &wire{text: "dinner?"})
	e, _ := r.until("a message", is("message", "id", token))
	if e["chat"] != groupID(family) || e["text"] != "dinner?" || e["from"] != "Anna" || e["notify"] != "text" {
		t.Errorf("a message: %v", e)
	}
	r.cmd(`{"cmd":"send","chat":%q,"text":"yes @Anna","reply_to":"%d","mentions":[{"text":"@Anna","id":%q}]}`, groupID(family), token, annaID)
	e, _ = r.until("ours", is("message", "status", "sent", "text", "yes @Anna"))
	w := r.v.groups[0]
	if w.text != "yes @Anna" || w.repliedMember != annaID || !slices.Equal(w.mentioned, []string{annaID}) {
		t.Errorf("the group got %+v", w)
	}
	r.cmd(`{"cmd":"react","chat":%q,"message":"%d","emoji":"🔥"}`, groupID(family), token)
	r.until("our reaction", is("reactions", "message", token, "reactions", "[map[count:1 emoji:🔥 mine:true]]"))
	r.v.say(sReaction(r.v.token(), family, atoi(e["id"].(string)), annaID, 2, "", time.Now().UnixMilli()))
	r.until("Anna's", is("reactions", "message", e["id"], "reactions", "[map[count:1 emoji:😄 mine:false]]"))
	r.cmd(`{"cmd":"members","chat":%q,"query":"an"}`, groupID(family))
	if e, _ = r.until("members", is("members")); fmt.Sprint(e["people"]) != "[map[avatar:p:person:ph1 id:"+annaID+" name:Anna]]" {
		t.Errorf("members: %v", e)
	}

	// a poll: its options come before it
	yes, no := r.v.inGroup(annaID, &wire{text: "Yes", info: `{"poll":{"type":"option"}}`}), r.v.inGroup(annaID, &wire{text: "No", info: `{"poll":{"type":"option"}}`})
	poll := r.v.inGroup(annaID, &wire{text: "Out?", clientMedia: 105, info: toJSON(obj{"poll": obj{"type": "poll", "tokens": []int64{yes, no}}})})
	e, _ = r.until("a poll", is("message", "id", poll))
	if p := fmt.Sprint(e["poll"]); !strings.Contains(p, "text:Yes") || !strings.Contains(p, "question:Out?") {
		t.Errorf("a poll: %v", p)
	}
	r.cmd(`{"cmd":"vote","chat":%q,"message":"%d","options":["%d"]}`, groupID(family), poll, yes)
	e, _ = r.until("our vote", is("message", "id", poll))
	if p := fmt.Sprint(e["poll"]); !strings.Contains(p, "mine:true percent:100 text:Yes votes:1") {
		t.Errorf("our vote: %v", p)
	}
	r.cmd(`{"cmd":"read","chat":%q,"message":"%d"}`, groupID(family), poll)
	r.v.said(129, 1)

	// a member who has lost the key gets it from here, a stranger does not
	r.v.say(sChange(&groupChange{group: family, token: r.v.token(), at: 1, kind: groupKeyWanted, forUs: true, actor: bobID}))
	r.v.say(sChange(&groupChange{group: family, token: r.v.token(), at: 1, kind: groupKeyWanted, forUs: true, actor: annaID}))
	b := &reader{b: r.v.said(322, 1)[0].body}
	b.skip(12)
	s := &groupSecret{count: b.u32(), body: sealed{b.bytes32(), b.raw(16)}}
	if b.u16(); b.str() != annaID {
		t.Error("the key went to somebody else")
	}
	b.str()
	b.u32()
	h := b.headerList()
	s.session, s.head = h[0].id, h[0].keyHeader
	if _, k, name, err := s.open(*r.anna.s); err != nil || name != "Family" || !bytes.Equal(k.pair.private, r.v.group.pair.private) {
		t.Errorf("the key: %q %v", name, err)
	}
	time.Sleep(50 * time.Millisecond)
	if n := len(r.v.said(322, 1)); n != 1 {
		t.Errorf("%d keys were given away", n)
	}

	r.v.say(sChange(&groupChange{group: family, token: r.v.token(), at: 1, kind: groupRemoved, actor: annaID, members: []groupMember{{id: meID}}}))
	r.until("we are out", is("message", "text", "removed Me"))
	r.cmd(`{"cmd":"send","id":"x","chat":%q,"text":"still here?"}`, groupID(family))
	r.until("a refusal", is("error", "for", "x"))
}

func TestLostConnection(t *testing.T) {
	r := newRig(t)
	r.up()
	r.v.mu.Lock()
	r.v.drop = 2
	r.v.mu.Unlock()
	r.cmd(`{"cmd":"send","chat":%q,"text":"through"}`, annaID)
	r.until("sent", is("message", "status", "sent", "text", "through"))
	r.v.mu.Lock()
	defer r.v.mu.Unlock()
	if len(r.v.directs) != 1 || len(r.v.seen) != 1 {
		t.Errorf("Anna got %d, under %d numbers", len(r.v.directs), len(r.v.seen))
	}
	// the same bytes each time: no key was used for two texts
	var sent [][]byte
	for _, f := range r.v.log {
		if f.kind == 302 {
			sent = append(sent, f.body)
		}
	}
	if len(sent) != 3 || !bytes.Equal(sent[0], sent[1]) || !bytes.Equal(sent[1], sent[2]) {
		t.Errorf("%d tries were not the same", len(sent))
	}
}

func TestNewDevice(t *testing.T) {
	r := newRig(t)
	r.up()
	r.cmd(`{"cmd":"send","chat":%q,"text":"one"}`, annaID)
	r.until("one", is("message", "status", "sent"))
	// Anna has a new phone: the server says so in place of taking a message
	r.v.mu.Lock()
	r.anna.id, r.anna.identity, r.anna.own, r.anna.s = 102, newPair(), newPreKey(), nil
	r.v.status = []int{9}
	r.v.mu.Unlock()
	r.cmd(`{"cmd":"send","chat":%q,"text":"two"}`, annaID)
	_, before := r.until("two", is("message", "status", "sent", "text", "two"))
	if !anyOf(before, func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "safety number changed") }) {
		t.Errorf("nobody was told of the new keys: %v", before)
	}
	r.v.mu.Lock()
	if n := len(r.v.directs); r.v.directs[n-1].text != "two" {
		t.Errorf("Anna got %+v", r.v.directs[n-1])
	}
	r.v.status = []int{4}
	r.v.mu.Unlock()
	r.cmd(`{"cmd":"send","id":"f","chat":%q,"text":"three"}`, annaID)
	r.until("failed", is("status", "status", "failed"))
	r.until("why", is("error", "for", "f"))
}

func TestUnreadable(t *testing.T) {
	r := newRig(t)
	r.up()
	r.cmd(`{"cmd":"send","chat":%q,"text":"hello"}`, annaID)
	e, _ := r.until("sent", is("message", "status", "sent"))
	id := atoi(e["id"].(string))
	// encrypted for a session this computer does not know
	lost := *r.anna
	other, _, err := initiate(newPair(), newPair().public, offer{555, newPair().public, newPair().public})
	if err != nil {
		t.Fatal(err)
	}
	lost.id, lost.s = 555, &other
	token := r.v.from(&lost, annaID, &wire{text: "secret"}, 0)
	e, _ = r.until("something came", is("message", "id", token))
	if !strings.Contains(e["text"].(string), "can't be read here yet") || e["notify"] != nil {
		t.Errorf("unreadable: %v", e)
	}
	ask := &reader{b: r.v.said(845, 1)[0].body}
	ask.u32()
	if m := ask.str(); m != annaID {
		t.Errorf("asked %s for it", m)
	}
	// she sends it again
	r.v.from(r.anna, annaID, &wire{text: "secret", info: toJSON(obj{"encryptionRecoveryInfo": obj{"token": token, "timestamp": 1}})}, 0)
	e, _ = r.until("it", is("message", "id", token, "text", "secret"))
	if e["notify"] != "text" {
		t.Errorf("readable: %v", e)
	}
	// and asks for one of ours: only what was meant for her
	r.v.say(newFrame(msgResend, func(w *writer) {
		w.str(bobID).i64(1).u16(1).bytes((&writer{}).i64(id).b)
	}))
	r.v.say(newFrame(msgResend, func(w *writer) {
		w.str(annaID).i64(2).u16(1).bytes((&writer{}).i64(id).b)
	}))
	r.v.said(302, 2)
	r.v.said(848, 2)
	time.Sleep(50 * time.Millisecond)
	r.v.mu.Lock()
	defer r.v.mu.Unlock()
	if a := decodeMessage(r.v.directs[len(r.v.directs)-1]); len(r.v.directs) != 2 || a.resent != id || a.c.Text != "hello" {
		t.Errorf("sent again: %d %+v", len(r.v.directs), a)
	}
}

func TestSessionFromAnna(t *testing.T) {
	r := newRig(t)
	r.up()
	// the server runs out of one-time keys and gets new ones
	r.v.say(newFrame(msgStockRequest, func(w *writer) { w.i64(5).u32(2) }))
	b := &reader{b: r.v.said(301, 1)[0].body}
	b.i64()
	b.u32()
	one := offer{101, b.raw(32), b.raw(32)}
	for i := range 2 {
		s, st, err := initiate(r.anna.identity, r.phone.identity.public, one)
		if err != nil {
			t.Fatal(err)
		}
		if i == 0 {
			r.v.mu.Lock()
			r.anna.s = &s
			r.v.mu.Unlock()
		}
		r.v.say(sSession(r.v.token(), annaID, r.anna.identity.public, st))
		ack := &reader{b: r.v.said(324, i+1)[i].body}
		ack.i64()
		if refused := ack.u32() != 0; refused != (i == 1) {
			t.Errorf("session %d refused: %v", i, refused) // a one-time key opens one
		}
	}
	token := r.v.from(r.anna, annaID, &wire{text: "first word"}, 0)
	r.until("it", is("message", "id", token, "text", "first word"))
}

func TestPeople(t *testing.T) {
	r := newRig(t)
	r.up()
	r.v.say(sPhoneBook(&phoneBook{[]person{{member: annaID, phone: "491234567", name: "Annie"}}, 5, true, 3}))
	r.v.said(171, 1)
	r.cmd(`{"cmd":"find","id":"1","query":"anni"}`)
	r.until("a contact", is("found", "for", "1", "kind", "person", "chat", annaID, "title", "Annie"))
	r.until("done", is("find_done", "for", "1"))
	r.cmd(`{"cmd":"find","id":"2","query":"+44 12345678","more":true}`)
	r.until("by number", is("found", "for", "2", "chat", bobID, "title", "Bob"))
	r.cmd(`{"cmd":"open_person","id":"3","user":%q}`, bobID)
	r.until("a chat", is("chat", "id", bobID, "title", "Bob"))
	r.until("opened", is("opened", "for", "3", "chat", bobID))
	r.cmd(`{"cmd":"history","chat":%q}`, annaID)
	r.until("she is there", is("presence", "user", annaID, "state", "online"))
	r.v.say(newFrame(msgTyping, func(w *writer) { w.raw(make([]byte, 20)).str(annaID).u8(1) }))
	r.until("typing", is("action", "who", "Annie", "action", "typing"))
	r.v.say(newFrame(61, func(w *writer) {
		w.i64(r.v.token()).str(annaID).raw(make([]byte, 24)).str("Anna").u8(1).str("").i64(time.Now().UnixMilli())
	}))
	r.until("a missed call", is("message", "chat", annaID, "text", "📞 missed call", "notify", "text"))
	// no Viber there
	r.cmd(`{"cmd":"send","id":"4","chat":%q,"text":"hey"}`, bobID)
	r.until("unreachable", is("error", "for", "4"))
}

func TestDisappearing(t *testing.T) {
	r := newRig(t)
	r.up()
	r.cmd(`{"cmd":"send","chat":%q,"text":"hello"}`, annaID)
	r.until("sent", is("message", "status", "sent"))
	r.v.say(newFrame(msgTimer, func(w *writer) { w.str(annaID).i64(0).i64(r.v.token()).u8(1).u32(1) }))
	r.until("told", is("message", "text", "messages now disappear 1s after they are read"))
	r.cmd(`{"cmd":"send","chat":%q,"text":"soon gone"}`, annaID)
	e, _ := r.until("sent", is("message", "status", "sent", "text", "soon gone"))
	r.until("gone", is("deleted", "ids", "["+e["id"].(string)+"]"))
}

func TestSignedOut(t *testing.T) {
	r := newRig(t)
	r.up()
	r.v.mu.Lock()
	r.v.refuse = 3
	r.v.mu.Unlock()
	r.v.cut()
	r.until("told", is("error"))
	r.until("again", is("auth", "state", "need_login"))
	if s := get(r.store, func(t *tx) string { return t.meta("account") }); s != "" {
		t.Error("the keys of the account are still here")
	}
	r.cmd(`{"cmd":"logout"}`)
	r.until("out", is("auth", "state", "logged_out"))
	if left, _ := os.ReadDir(r.dir); len(left) != 0 {
		t.Errorf("left behind: %v", left)
	}
}

// media: Viber's media server and the storage behind it.
type media struct {
	t     *testing.T
	mu    sync.Mutex
	kept  map[string][]byte
	asked []string
	stale bool
}

func (m *media) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	m.mu.Lock()
	defer m.mu.Unlock()
	if strings.HasPrefix(r.URL.Path, "/store/") {
		if r.Header.Get("Authorization") != "" {
			m.t.Error("the storage got the pass")
		}
		if r.Method == "PUT" {
			if r.Header.Get("X-Amz-Meta") != "signed" || r.Header.Get("Content-Type") != "" {
				m.t.Errorf("headers: %v", r.Header)
			}
			m.kept[r.URL.Path] = body
			return
		}
		w.Write(m.kept[r.URL.Path])
		return
	}
	if r.Header.Get("Authorization") != "Bearer pass" {
		m.t.Error("no pass")
	}
	if m.stale {
		m.stale = false
		w.WriteHeader(401)
		return
	}
	var names []string
	for _, p := range strings.Split(r.URL.RawQuery, "&") {
		n, _, _ := strings.Cut(p, "=")
		names = append(names, n)
	}
	// as the real one does: a phone's version with a phone's kind
	if q := r.URL.Query(); q.Get("styp") != "1" || !regexp.MustCompile(`^\d+\.\d+\.\d+\.\d+-0000000$`).MatchString(q.Get("xuav")) {
		w.WriteHeader(403)
		fmt.Fprintf(w, `{"Trace":{"Call-Result":"RequestInvalidParam_452","Call-Details":"ua-version value was: %s"}}`, q.Get("xuav"))
		return
	}
	if !sort.StringsAreSorted(names) {
		m.t.Error("the parameters are not in order")
	}
	m.asked = append(m.asked, r.Method+" "+r.URL.Path)
	if r.Method == "ALLOC" {
		at := func(what string) obj {
			return obj{"Method": "PUT", "Url": "http://" + r.Host + "/store/" + what, "Signed": obj{"Content-MD5": "md5", "Custom": obj{"x-amz-meta": "signed"}}}
		}
		fmt.Fprint(w, toJSON(obj{"Media": obj{"ObjectID": "0123456789abcdef", "Upload": at("file"), "UploadVariant": at("still")}}))
		return
	}
	http.Redirect(w, r, "/store/"+r.URL.Query().Get("dlid"), 302)
}

func TestFiles(t *testing.T) {
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("no ffmpeg")
	}
	r := newRig(t)
	m := &media{t: t, kept: map[string][]byte{}, stale: true}
	srv := httptest.NewServer(m)
	defer srv.Close()
	r.media = newMediaServer(nil)
	r.media.up, r.media.down = srv.URL+"/api/v2", srv.URL
	r.up()
	dir := t.TempDir()
	pic, clip := filepath.Join(dir, "Sea.png"), filepath.Join(dir, "clip.mp4")
	for _, args := range [][]string{
		{"-f", "lavfi", "-i", "testsrc=s=640x480:d=0.1", "-frames:v", "1", pic},
		{"-f", "lavfi", "-i", "testsrc=s=320x240:d=1:r=10", "-c:v", "libx264", "-metadata", "location=+50.0+030.0/", clip},
	} {
		if out, err := exec.Command("ffmpeg", append([]string{"-v", "error"}, args...)...).CombinedOutput(); err != nil {
			t.Fatalf("%v %s", err, out)
		}
	}
	r.cmd(`{"cmd":"send_file","id":"p","chat":%q,"path":%q,"caption":"the sea"}`, annaID, pic)
	e, _ := r.until("sent", is("message", "status", "sent"))
	if md := e["media"].(map[string]any); e["text"] != "the sea" || md["kind"] != "photo" || md["w"] != 640.0 {
		t.Errorf("a photo: %v", e)
	}
	r.v.mu.Lock()
	w := r.v.directs[0]
	r.v.mu.Unlock()
	c := decodeMessage(w).c
	if c.Kind != "photo" || c.Text != "the sea" || c.File.Name != "Sea.jpg" || w.object != 0x0123456789abcdef || len(w.thumb) == 0 || len(w.thumb) > 10<<10 {
		t.Errorf("Anna got %+v with %d bytes of a small one", c, len(w.thumb))
	}
	// she can open it
	var got bytes.Buffer
	if err := decryptFile(bytes.NewReader(m.kept["/store/file"]), &got, w.key); err != nil || !bytes.HasPrefix(got.Bytes(), []byte{0xff, 0xd8}) {
		t.Error("the file she gets:", err)
	}

	r.cmd(`{"cmd":"send_file","chat":%q,"path":%q}`, annaID, clip)
	e, _ = r.until("sent", is("message", "status", "sent"))
	md := e["media"].(map[string]any)
	if md["kind"] != "video" || md["play"].(map[string]any)["duration"] != 1.0 {
		t.Errorf("a video: %v", e)
	}
	got.Reset()
	if err := decryptFile(bytes.NewReader(m.kept["/store/file"]), &got, r.v.directs[1].key); err != nil || bytes.Contains(got.Bytes(), []byte("+50.0")) {
		t.Error("the video tells where it was taken, or can't be opened:", err)
	}
	if m.kept["/store/still"] == nil {
		t.Error("no picture beside the video")
	}

	// one from her
	key := decodeMediaKey(r.v.directs[0].info[strings.Index(r.v.directs[0].info, `"EncParams":"`)+13:][:48])
	if key == nil {
		t.Fatal("no key in the metadata")
	}
	var enc bytes.Buffer
	k, _, _ := encryptFile(strings.NewReader("a picture"), &enc)
	m.mu.Lock()
	m.kept["/store/dl9"] = enc.Bytes()
	m.kept["/store/ph1"] = []byte("her face")
	m.kept["/store/bad"] = append([]byte{1}, enc.Bytes()[1:]...)
	m.mu.Unlock()
	token := r.v.from(r.anna, annaID, &wire{media: mediaPhoto, download: "dl9", bucket: "b", key: k, thumb: []byte("small"), info: `{"fileInfo":{"FileName":"x.jpg","mediaInfo":{"Width":9,"Height":7}}}`}, 0)
	e, _ = r.until("her photo", is("message", "id", token))
	file := e["media"].(map[string]any)["file"]
	r.cmd(`{"cmd":"download","file":%q}`, file)
	e, _ = r.until("it", is("file", "file", file))
	if b, _ := os.ReadFile(e["path"].(string)); string(b) != "a picture" {
		t.Errorf("her photo: %q", b)
	}
	r.cmd(`{"cmd":"download","file":"p:person:ph1"}`)
	e, _ = r.until("her face", is("file", "file", "p:person:ph1"))
	if b, _ := os.ReadFile(e["path"].(string)); string(b) != "her face" {
		t.Errorf("her face: %q", b)
	}
	// one that was changed on the way is not kept
	token = r.v.from(r.anna, annaID, &wire{media: mediaPhoto, download: "bad", key: k, info: `{}`}, 0)
	r.until("another", is("message", "id", token))
	name := fmt.Sprintf("m:%s|%d", annaID, token)
	r.cmdDownload(name)
	if _, err := os.Stat(r.fileOf(name)); err == nil {
		t.Error("a changed file was kept")
	}
	if !gifHost("https://media.giphy.com/x.gif") || gifHost("https://giphy.com.evil.example/x") || gifHost("http://127.0.0.1/x") {
		t.Error("which addresses are fetched")
	}
}

// The phone's side of linking.
func TestLinking(t *testing.T) {
	for _, encrypted := range []bool{false, true} {
		deviceKey, identity := random(32), newPair()
		var mu sync.Mutex
		var code string
		scanned := make(chan struct{})
		var asked []string
		sealFor := func(text []byte, nonce uint64) []byte {
			mu.Lock()
			u, err := url.Parse(code)
			mu.Unlock()
			if err != nil {
				t.Fatal(err)
			}
			to, err := base64.URLEncoding.DecodeString(strings.ReplaceAll(u.Query().Get("k"), ".", "="))
			if err != nil {
				t.Fatal(err)
			}
			once := newPair()
			shared, _ := once.agree(to)
			secret := hash(shared)
			body := salsaXOR(secret, nonce, text)
			return slices.Concat(once.public, body, mac(secret, body))
		}
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			b, _ := io.ReadAll(r.Body)
			f := r.URL.Query().Get("function")
			mu.Lock()
			asked = append(asked, f+" "+string(b))
			mu.Unlock()
			more := ""
			if f == "ActivateUser" {
				more = "<DeviceKey>" + hex.EncodeToString(deviceKey) + "</DeviceKey><MID>" + meID + "</MID>"
			}
			fmt.Fprintf(w, "<%sResponse><Status>1</Status><QRCodeTTL>600</QRCodeTTL>%s</%[1]sResponse>", f, more)
		}))
		waiting, linked := newViber(t, unlinked(nil)), newViber(t, credentials{nil, deviceKey, meID})
		waiting.answers[6] = func(frame) *frame {
			<-scanned
			plain, sealed := "123456", []byte{}
			if encrypted {
				plain, sealed = "", sealFor([]byte("123456"), codeNonce)
			}
			f := newFrame(296, func(w *writer) {
				w.raw(make([]byte, 20)).i64(7).bytes(sealed).str(plain).str("+36201234567").str("36").str("201234567")
			})
			return &f
		}
		linked.answers[6] = func(frame) *frame {
			f := newFrame(msgStockRequest, func(w *writer) { w.i64(9).u32(3) })
			return &f
		}
		linked.answers[301] = func(frame) *frame {
			f := newFrame(msgSharedIdentity, func(w *writer) {
				w.raw(make([]byte, 20)).i64(8).bytes(sealFor(identity.private, identityNonce))
			})
			return &f
		}
		a, err := newApp(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		lines := watch(t)
		a.servers, a.pauses = []string{linked.ln.Addr().String()}, []time.Duration{10 * time.Millisecond}
		a.link = func() *linker {
			l := newLinker(srv.Client())
			l.url, l.pause = srv.URL, 10*time.Millisecond
			l.servers = []string{waiting.ln.Addr().String(), linked.ln.Addr().String()}
			return l
		}
		a.do(command{Cmd: "start"})
		e, _ := until(t, lines, "need_login", is("auth", "state", "need_login"))
		if fmt.Sprint(e["methods"]) != "[qr]" {
			t.Errorf("methods: %v", e)
		}
		a.do(command{Cmd: "login", Method: "qr"})
		e, _ = until(t, lines, "the code", is("auth", "state", "qr"))
		mu.Lock()
		code = e["link"].(string)
		mu.Unlock()
		close(scanned)
		until(t, lines, "ready", is("auth", "state", "ready", "id", "+36201234567"))
		if !strings.HasPrefix(code, "viber://auth?u=") || !strings.HasSuffix(code, ".&r=1&v=2") {
			t.Errorf("the code: %s", code)
		}
		linked.said(292, 1)
		mu.Lock()
		if len(asked) != 3 || !strings.Contains(asked[1], "<SecondaryDevice>1</SecondaryDevice>") || !strings.Contains(asked[1], "<PhoneNumber>201234567</PhoneNumber>") ||
			!strings.Contains(asked[2], "<ActivationCode>123456</ActivationCode>") {
			t.Errorf("asked: %v", asked)
		}
		mu.Unlock()
		var acc account
		s := get(a.store, func(t *tx) string { return t.meta("account") })
		if err := json.Unmarshal([]byte(s), &acc); err != nil || acc.Member != meID || !bytes.Equal(acc.Key, deviceKey) || !bytes.Equal(acc.Identity, identity.private) {
			t.Errorf("kept: %v %v", s, err)
		}
		if st, err := os.Stat(filepath.Join(a.dir, "viber.db")); err != nil || st.Mode().Perm()&0o077 != 0 {
			t.Errorf("who may read the keys: %v %v", st.Mode(), err)
		}
		linked.mu.Lock()
		if linked.model != "underchat Linux (x86_64)" {
			t.Errorf("called %q", linked.model)
		}
		linked.mu.Unlock()
		a.mu.Lock()
		a.stop()
		a.mu.Unlock()
		srv.Close()
	}
}

// Communities and people with an old Viber: no end-to-end encryption.
func TestUnencrypted(t *testing.T) {
	r := newRig(t)
	r.up()
	token := r.v.token()
	r.v.say(sPlainDirect(token, annaID, "Anna", time.Now().UnixMilli(), false, &wire{text: "from an old phone"}, 0))
	if e, _ := r.until("a plain message", is("message", "id", token)); e["chat"] != annaID || e["text"] != "from an old phone" || e["mine"] == true {
		t.Errorf("a plain message: %v", e)
	}
	token = r.v.token()
	r.v.say(sPlainDirect(token, annaID, "Anna", time.Now().UnixMilli(), true, &wire{text: "written on my phone"}, 0))
	if e, _ := r.until("our own from the phone", is("message", "id", token)); e["chat"] != annaID || e["mine"] != true {
		t.Errorf("our own from the phone: %v", e)
	}
	token = r.v.token()
	r.v.say(sPlainGroup(99, "Linux users", token, bobID, "Bob", time.Now().UnixMilli(), &wire{text: "hi all"}, 0))
	if e, _ := r.until("in a plain group", is("message", "id", token)); e["chat"] != groupID(99) || e["text"] != "hi all" || e["from"] != "Bob" {
		t.Errorf("in a plain group: %v", e)
	}
}

func TestReason(t *testing.T) {
	if got := reason([]byte(`{ "Trace":{ "Call-Result":"RequestInvalidParam_452", "Call-Details":"ua-version value was: 27" }}`)); got != " (ua-version)" {
		t.Errorf("%q", got)
	}
	if got := reason([]byte("<html>")); got != "" {
		t.Errorf("%q", got)
	}
}
