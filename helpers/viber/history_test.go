package main

import (
	"archive/zip"
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// Values worked out by another program from the description of the format.
func TestDeviceCipher(t *testing.T) {
	key := make([]byte, 16)
	for i := range key {
		key[i] = byte(i)
	}
	s := seal(key, []byte(`{"Action":"Handshake"}`), dataNonce)
	if hex.EncodeToString(s.text) != "36c24c6c71c600ff3f2e8c8c36ec88cdebc9a1f127f8" || hex.EncodeToString(s.tag) != "ee0fca0bd1d2bf02f43d16b7934d5d0b" {
		t.Errorf("%x %x", s.text, s.tag)
	}
	file, _ := hex.DecodeString("0cd54d371efd6e75b1")
	var out bytes.Buffer
	if err := decryptFile(bytes.NewReader(file), &out, decodeMediaKey("AQAAAAABAgMEBQYHCAkKCwwNDg+KnzXCRKR+MD5nHoL8MQSU")); err != nil || out.String() != "PK\x03\x04hello" {
		t.Errorf("%q %v", out.String(), err)
	}
}

// The other end: messages as a phone writes them into its archive.
type oldWriter struct{ direct, group writer }

func (w *oldWriter) add(to *writer, rec []byte) { to.u16(len(rec)).raw(rec) }

func (w *oldWriter) key(b *writer, k *mediaKey) *writer {
	if k == nil {
		return b.raw(make([]byte, 34))
	}
	return b.raw(k.key).raw(k.digest).u16(int(k.flags))
}

func (w *oldWriter) say(who, name string, token, at int64, flags uint32, m *wire, timer int) {
	b := (&writer{}).str(who).raw(make([]byte, 20)).i64(token).str(m.text).i64(at).u32(flags).u32(7).i32(m.lon).i32(m.lat).u8(m.media)
	b.str(m.bucket).str(m.download).bytes(m.thumb).str(name).i64(at).u32(m.duration).u32(0).str(m.info)
	w.key(b, m.key).u16(0).u32(uint32(timer)).str("")
	w.add(&w.direct, b.b)
}

func (w *oldWriter) inGroup(group int64, title, who, name string, token, at int64, flags uint32, m *wire, kind int) {
	b := (&writer{}).raw(make([]byte, 20)).i64(group).str(title).i64(token).str(who).str(m.text).i64(at).u32(flags).u32(7).str(name).i64(at)
	b.i32(m.lon).i32(m.lat).u8(m.media).str(m.bucket).str(m.download).bytes(m.thumb).u32(m.duration).u32(0).str(m.info).u32(0)
	w.key(b, m.key).u16(0).u32(0).u8(kind)
	w.add(&w.group, b.b)
}

func (w *oldWriter) zip(t *testing.T) []byte {
	var out bytes.Buffer
	z := zip.NewWriter(&out)
	for name, b := range map[string][]byte{"messages.bin": w.direct.b, "group_messages.bin": w.group.b, "../../evil": []byte("no")} {
		f, err := z.Create(name)
		if err != nil {
			t.Fatal(err)
		}
		f.Write(b)
	}
	if err := z.Close(); err != nil {
		t.Fatal(err)
	}
	return out.Bytes()
}

// hear: what the computer says to the phone.
func (r *rig) hear(f frame) string {
	b := &reader{b: f.body}
	b.skip(20)
	body := sealed{b.bytes32(), b.raw(16)}
	heads := b.headerList()
	b.u16()
	if flags := b.i64(); flags != 1 || len(heads) != 1 {
		r.t.Errorf("flags %d, %d keys", flags, len(heads))
		return ""
	}
	r.v.mu.Lock()
	defer r.v.mu.Unlock()
	s, key, err := r.phone.s.unwrap(heads[0].keyHeader)
	if err != nil {
		r.t.Error("to the phone:", err)
		return ""
	}
	r.phone.s = &s
	text, err := body.open(key, dataNonce)
	if err != nil {
		r.t.Error("to the phone:", err)
	}
	return string(text)
}

func (r *rig) phoneSays(what obj, flags int64) {
	key := random(16)
	r.v.mu.Lock()
	s, h, err := r.phone.s.wrap(key)
	r.phone.s = &s
	r.v.mu.Unlock()
	if err != nil {
		r.t.Error(err)
	}
	text := []byte(toJSON(what))
	body := seal(key, text, dataNonce)
	if flags&devicesPlain != 0 {
		body = sealed{text, make([]byte, 16)}
	}
	token := r.v.token()
	r.v.say(newFrame(msgFromDevice, func(w *writer) {
		w.raw(make([]byte, 20)).bytes32(body.text).raw(body.tag)
		w.u32(h.epoch).u32(h.counter).raw(h.ratchet).raw(h.wrapped)
		w.u32(r.phone.id).u16(0).i64(token).i64(flags).str("")
	}))
}

func TestOldChats(t *testing.T) {
	r := newRig(t)
	r.phonePause, r.phonePatience = 5*time.Millisecond, time.Second
	m := &media{t: t, kept: map[string][]byte{}}
	srv := httptest.NewServer(m)
	defer srv.Close()
	r.media = newMediaServer(nil)
	r.media.up, r.media.down = srv.URL, srv.URL
	udid := hex.EncodeToString(r.v.cred[0].udid)

	old := func(days int) (token, at int64) {
		at = time.Now().Add(-time.Duration(days) * 24 * time.Hour).Truncate(time.Millisecond).UnixMilli()
		return (at - 0x4400000000) << 22, at
	}
	w := &oldWriter{}
	t1, a1 := old(300)
	t2, a2 := old(299)
	t3, a3 := old(200)
	w.say("4915700000001", "Vera", t1, a1, 0, &wire{text: "привіт"}, 0) // nobody the computer has heard of
	w.say(annaID, "Anna", t2, a2, 0, &wire{text: "see you?"}, 0)
	w.say(annaID, "Me", t2+1, a2+1000, 0x20, &wire{text: "yes", info: toJSON(obj{"quote": obj{"token": t2, "memberID": annaID, "text": "see you?"}})}, 0)
	w.say(annaID, "Anna", t2+2, a2+2000, 0, &wire{text: "see you at 9?", info: toJSON(obj{"edit": obj{"token": t2}})}, 0)
	w.say(annaID, "Anna", t2+3, a2+3000, 0, &wire{info: toJSON(obj{"quote": obj{"token": t2 + 1}, "1on1reactions": obj{"reaction_v1": 3}})}, 0)
	w.say(annaID, "Anna", 0, a2+4000, 0, &wire{text: "without a number"}, 0)
	var enc bytes.Buffer
	key, _, _ := encryptFile(strings.NewReader("\xff\xd8 a photo"), &enc)
	m.kept["/store/0-02-05-abc"] = enc.Bytes()
	w.say(annaID, "Anna", t3, a3, 0, &wire{media: mediaPhoto, download: "1234567890123", key: key, thumb: []byte{0xff, 0xd8, 0xff, 1}, text: "look"}, 0)
	w.add(&w.direct, []byte{9, 0, 1})                            // damaged
	w.say(annaID, "Anna", 77, 5, 0, &wire{text: "from 1970"}, 0) // means something else
	w.say(annaID, "Anna", t3+1, a3+1000, 0, &wire{text: "after the damaged one"}, 0)
	w.inGroup(family, "Family", annaID, "Anna", t3+2, a3, 0, &wire{text: "dinner on friday"}, 1)
	w.inGroup(family, "Family", "+15551234567", "Me", t3+3, a3+1000, 0, &wire{text: "fine"}, 1)
	w.inGroup(4242, "", meID, "", t3+4, a3, 0, &wire{text: "buy milk"}, groupNotes)

	var sealedZip bytes.Buffer
	zipKey, _, err := encryptFile(bytes.NewReader(w.zip(t)), &sealedZip)
	if err != nil {
		t.Fatal(err)
	}
	var heard []string
	r.v.answers[msgToDevices] = func(f frame) *frame {
		text := r.hear(f)
		heard = append(heard, text)
		reply := obj{"Type": "SyncHistory", "SecondaryID": strings.ToUpper(udid)}
		var q struct{ Action string }
		_ = json.Unmarshal([]byte(text), &q)
		switch q.Action {
		case "Handshake":
			reply["Action"] = "Handshake"
			r.phoneSays(reply, 1)
		case "Request":
			// not the phone's word: not encrypted, or about another computer
			r.phoneSays(obj{"Type": "SyncHistory", "Action": "Completed", "DownloadID": "evil", "DownloadEP": zipKey.encode()}, 1|devicesPlain)
			r.phoneSays(obj{"Type": "SyncHistory", "Action": "Completed", "SecondaryID": "ab", "DownloadID": "evil", "DownloadEP": zipKey.encode()}, 1)
			reply["Action"], reply["Status"] = "Reply", "Accepted"
			r.phoneSays(reply, 1)
			reply["Action"], reply["Progress"] = "Progress", 40
			r.phoneSays(reply, 1)
			m.mu.Lock()
			m.kept["/store/0-01-05-zip"] = sealedZip.Bytes()
			m.mu.Unlock()
			reply["Action"], reply["DownloadID"], reply["DownloadEP"] = "Completed", "0-01-05-zip", zipKey.encode()
			r.phoneSays(reply, 1)
		}
		return nil
	}
	r.v.answers[528] = func(f frame) *frame {
		q := &reader{b: f.body}
		seq, _, object := q.u32(), q.u16(), q.i64()
		a := newFrame(529, func(w *writer) { w.u32(seq).u32(0).u16(1).i64(object).str("0-02-05-abc").str("") })
		if object != 1234567890123 {
			t.Error("which file?", object)
		}
		return &a
	}
	r.up()
	// one that came before the archive does, and is not read yet
	r.cmd(`{"cmd":"send","chat":%q,"text":"hello"}`, annaID)
	r.until("sent", is("message", "status", "sent"))
	live := r.v.from(r.anna, annaID, &wire{text: "are you there?"}, 0)
	r.until("a live one", is("message", "id", live))

	r.cmd(`{"cmd":"old_chats"}`)
	r.until("the question", func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "agree") })
	r.until("progress", func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "40%") })
	_, before := r.until("news", is("history_new"))
	for _, e := range before {
		if e["ev"] == "message" || e["notify"] != nil {
			t.Errorf("an old message was announced: %v", e)
		}
	}
	r.until("the end", func(e event) bool { return strings.HasPrefix(fmt.Sprint(e["text"]), "Viber: 9 older") })
	if len(heard) != 3 || !strings.Contains(heard[0], `"Canceled"`) || heard[1] != `{"Action":"Handshake","SecondaryID":"`+udid+`","Type":"SyncHistory"}` ||
		heard[2] != `{"Action":"Request","MyNotes":true,"SecondaryID":"`+udid+`","Type":"SyncHistory"}` {
		t.Errorf("the phone heard %q", heard)
	}

	page := func(chat string) (out []string) {
		r.cmd(`{"cmd":"history","chat":%q}`, chat)
		_, all := r.until("history", is("history_done", "chat", chat))
		for _, e := range all {
			if e["ev"] == "message" {
				out = append(out, fmt.Sprintf("%v: %v%v%v", e["from"], e["text"], map[any]string{true: " (edited)"}[e["edited"]], map[bool]string{true: " +"}[e["reactions"] != nil]))
			}
		}
		return out
	}
	want := func(chat string, lines ...string) {
		t.Helper()
		if got := page(chat); strings.Join(got, "\n") != strings.Join(lines, "\n") {
			t.Errorf("%s has\n%s\nnot\n%s", chat, strings.Join(got, "\n"), strings.Join(lines, "\n"))
		}
	}
	want(annaID, "Anna: see you at 9? (edited)", "Me: yes +", "Anna: without a number", "Anna: look", "Anna: after the damaged one", "Me: hello", "Anna: are you there?")
	want("+4915700000001", "Vera: привіт")
	want(groupID(family), "Anna: dinner on friday", "Me: fine")
	want(groupID(4242), "Me: buy milk")
	r.app.store.do(func(x *tx) error {
		c, _ := x.chat(annaID)
		if n := x.unread(c); n != 1 {
			t.Errorf("%d unread", n)
		}
		c, _ = x.chat("+4915700000001")
		if n := x.unread(c); n != 0 || r.app.title(x, c) != "Vera" {
			t.Errorf("%d unread of %s", n, r.app.title(x, c))
		}
		return nil
	})
	// a photo of an old message
	r.cmd(`{"cmd":"download","file":"m:%s|%d"}`, annaID, t3)
	r.until("the photo", is("file", "file", fmt.Sprintf("m:%s|%d", annaID, t3)))

	// again: nothing twice
	r.cmd(`{"cmd":"old_chats"}`)
	r.until("the end", func(e event) bool { return strings.HasPrefix(fmt.Sprint(e["text"]), "Viber: 0 older") })
	want(annaID, "Anna: see you at 9? (edited)", "Me: yes +", "Anna: without a number", "Anna: look", "Anna: after the damaged one", "Me: hello", "Anna: are you there?")
}

func TestPhoneSaysNo(t *testing.T) {
	r := newRig(t)
	r.phonePause, r.phonePatience = 5*time.Millisecond, 100*time.Millisecond
	r.up()
	r.cmd(`{"cmd":"old_chats"}`)
	r.until("silence", func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "did not answer") })
	r.v.mu.Lock()
	r.v.answers[msgToDevices] = func(f frame) *frame {
		text := r.hear(f)
		if strings.Contains(text, "Handshake") {
			r.phoneSays(obj{"Type": "SyncHistory", "Action": "Handshake"}, 1)
		} else if strings.Contains(text, "Request") {
			r.phoneSays(obj{"Type": "SyncHistory", "Action": "Reply", "Status": "Rejected"}, 1)
			// not agreed to: not taken
			r.phoneSays(obj{"Type": "SyncHistory", "Action": "Completed", "DownloadID": "x", "DownloadEP": "y"}, 1)
		}
		return nil
	}
	r.v.mu.Unlock()
	r.cmd(`{"cmd":"old_chats"}`)
	r.until("no", func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "said no") })
	r.v.said(486, 3)
	if s := get(r.app.store, func(x *tx) string { return x.meta(oldChats) }); s != "refused" {
		t.Error(s)
	}
}

func TestOldChatsAreAskedForOnce(t *testing.T) {
	r := newRig(t)
	r.askedPhone = false
	r.phonePause, r.phonePatience = 5*time.Millisecond, 50*time.Millisecond
	r.up()
	r.v.said(msgToDevices, 2)
	r.until("silence", func(e event) bool { return strings.Contains(fmt.Sprint(e["text"]), "did not answer") })
	n := len(r.v.said(msgToDevices, 4))
	r.v.cut()
	r.v.said(449, 1)
	time.Sleep(200 * time.Millisecond)
	if now := len(r.v.said(msgToDevices, 4)); now != n {
		t.Errorf("asked %d times, then %d", n, now)
	}
}

func FuzzOldMessage(f *testing.F) {
	w := &oldWriter{}
	w.say("4915700000001", "Vera", 5, 6, 0, &wire{text: "a", info: `{"quote":{"token":1}}`}, 3)
	w.inGroup(1, "g", "x", "y", 5, 6, 0, &wire{text: "a"}, 1)
	f.Add(w.direct.b[2:])
	f.Add(w.group.b[2:])
	f.Fuzz(func(t *testing.T, b []byte) {
		for _, read := range []func([]byte) (*oldMessage, error){readOldDirect, readOldGroup} {
			if m, err := read(b); err == nil && m.tidy() {
				decodeMessage(&m.w)
			}
		}
	})
}
