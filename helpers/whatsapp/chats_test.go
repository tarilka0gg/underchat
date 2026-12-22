package main

import (
	"sync"
	"testing"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/proto/waSyncAction"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	"google.golang.org/protobuf/proto"
)

func testApp(t *testing.T) *app {
	t.Helper()
	st, err := openDB(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })
	return &app{dir: t.TempDir(), log: errLog{mod: "test", mu: &sync.Mutex{}}, store: st,
		asked: map[string]bool{}, requested: map[string]string{}, fetching: map[string]bool{}, noPicture: map[string]bool{}, watched: map[string]bool{}}
}

const ann = "15550100001@s.whatsapp.net"
const group = "1203630@g.us"

func put(t *testing.T, a *app, id string, ts int64, m *waE2E.Message) {
	t.Helper()
	if err := a.store.putMsg(msgRow{chat: group, id: id, sender: ann, ts: ts, push: "Ann", msg: m}); err != nil {
		t.Fatal(err)
	}
}

func TestHistoryPagesOldestFirst(t *testing.T) {
	a := testApp(t)
	for i, id := range []string{"a", "b", "c", "d", "e"} {
		put(t, a, id, int64(100+i), &waE2E.Message{Conversation: proto.String(id)})
	}
	ids := func(rs []msgRow) (s string) {
		for _, r := range rs {
			s += r.id
		}
		return
	}
	if got := ids(a.store.history(group, "", 2)); got != "de" {
		t.Fatalf("newest page %q", got)
	}
	if got := ids(a.store.history(group, "d", 2)); got != "bc" {
		t.Fatalf("older page %q", got)
	}
	if got := ids(a.store.history(group, "a", 2)); got != "" {
		t.Fatalf("before the first %q", got)
	}
}

func TestMessageEventTextReplyMediaReactions(t *testing.T) {
	a := testApp(t)
	put(t, a, "q1", 100, &waE2E.Message{Conversation: proto.String("the question")})
	put(t, a, "r1", 101, &waE2E.Message{ExtendedTextMessage: &waE2E.ExtendedTextMessage{Text: proto.String("the answer"),
		ContextInfo: &waE2E.ContextInfo{StanzaID: proto.String("q1"), QuotedMessage: &waE2E.Message{Conversation: proto.String("the question")}}}})
	put(t, a, "p1", 102, &waE2E.Message{ImageMessage: &waE2E.ImageMessage{Caption: proto.String("look"), Width: proto.Uint32(800), Height: proto.Uint32(600)}})
	put(t, a, "v1", 103, &waE2E.Message{AudioMessage: &waE2E.AudioMessage{PTT: proto.Bool(true), Seconds: proto.Uint32(4)}})
	a.store.setReaction(group, "q1", ann, "👍")
	a.store.setReaction(group, "q1", "4477@s.whatsapp.net", "👍")
	a.store.setReaction(group, "q1", "4488@s.whatsapp.net", "😂")

	r, _ := a.store.getMsg(group, "r1")
	ev := a.msgEvent(r)
	if ev["text"] != "the answer" || ev["reply_to"] != "q1" || ev["quote"] != "the question" || ev["from"] != "Ann" {
		t.Fatalf("answer: %v", ev)
	}
	if ev["avatar"] != "p:"+ann {
		t.Fatalf("a message carries the sender's picture: %v", ev["avatar"])
	}
	p, _ := a.store.getMsg(group, "p1")
	md := a.msgEvent(p)["media"].(map[string]any)
	if md["kind"] != "photo" || md["file"] != "m:"+group+"|p1" || md["w"] != uint32(800) {
		t.Fatalf("photo: %v", md)
	}
	v, _ := a.store.getMsg(group, "v1")
	vm := a.msgEvent(v)["media"].(map[string]any)
	if vm["kind"] != "voice" || vm["play"].(map[string]any)["duration"] != uint32(4) {
		t.Fatalf("voice: %v", vm)
	}
	q, _ := a.store.getMsg(group, "q1")
	rs := a.msgEvent(q)["reactions"].([]map[string]any)
	if len(rs) != 2 || rs[0]["emoji"] != "👍" || rs[0]["count"] != 2 {
		t.Fatalf("reactions: %v", rs)
	}
	a.store.setReaction(group, "q1", ann, "")
	if rs := a.store.reactions(group, "q1", func(string) bool { return false }); rs[0]["count"] != 1 {
		t.Fatalf("taken back: %v", rs)
	}
}

func TestWrappedAndControlMessages(t *testing.T) {
	inner := &waE2E.Message{Conversation: proto.String("hidden")}
	if text(&waE2E.Message{EphemeralMessage: &waE2E.FutureProofMessage{Message: inner}}) != "hidden" {
		t.Fatal("ephemeral text")
	}
	if !isControl(&waE2E.Message{ReactionMessage: &waE2E.ReactionMessage{}}) {
		t.Fatal("a reaction is no message of its own")
	}
	if !isControl(&waE2E.Message{SenderKeyDistributionMessage: &waE2E.SenderKeyDistributionMessage{}}) {
		t.Fatal("a bare group key is not shown")
	}
	if isControl(&waE2E.Message{Conversation: proto.String("hi"), SenderKeyDistributionMessage: &waE2E.SenderKeyDistributionMessage{}}) {
		t.Fatal("a message that brings a key along is shown")
	}
	if kindOf(&waE2E.Message{VideoMessage: &waE2E.VideoMessage{GifPlayback: proto.Bool(true)}}) != "gif" {
		t.Fatal("gif")
	}
}

func TestChatsNewestFirstKeepNames(t *testing.T) {
	a := testApp(t)
	a.store.upsertChat(group, "Rust devs", 100, 3, false)
	a.store.upsertChat(ann, "", 200, 0, false)
	a.store.upsertChat(group, "", 150, -1, false) // a message: no name, unread kept
	cs := a.store.chats()
	if len(cs) != 2 || cs[0].jid != ann || cs[1].name != "Rust devs" || cs[1].ts != 150 || cs[1].unread != 3 {
		t.Fatalf("chats: %+v", cs)
	}
	a.store.bumpUnread(group, 1)
	if c, _ := a.store.chat(group); c.unread != 4 {
		t.Fatalf("unread %d", c.unread)
	}
}

func TestMentionsBecomeNumbers(t *testing.T) {
	txt, jids := withMentions("hi @Ann and @Bob!", []mention{{Text: "@Ann", ID: "15550100001@s.whatsapp.net"}, {Text: "@Bob", ID: "12345@lid"}})
	if txt != "hi @15550100001 and @12345!" {
		t.Fatalf("text %q", txt)
	}
	if len(jids) != 2 || jids[0] != "15550100001@s.whatsapp.net" || jids[1] != "12345@lid" {
		t.Fatalf("jids %v", jids)
	}
}

func TestStatusOnlyMovesOn(t *testing.T) {
	st, err := openDB(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	st.putMsg(msgRow{chat: "c", id: "m", sender: "me", fromMe: true, ts: 1, msg: &waE2E.Message{Conversation: proto.String("hi")}})
	for _, step := range []struct {
		to   string
		want bool
	}{{"sent", true}, {"read", true}, {"delivered", false}, {"read", false}} {
		if got := st.setStatus("c", "m", step.to); got != step.want {
			t.Fatalf("to %s: %v", step.to, got)
		}
	}
	r, _ := st.getMsg("c", "m")
	if r.status != "read" {
		t.Fatalf("status %q", r.status)
	}
}

// Messages of the same second keep the order they came in (WhatsApp counts
// whole seconds, and its ids are random).
func TestSameSecondKeepsItsOrder(t *testing.T) {
	a := testApp(t)
	want := ""
	for _, id := range []string{"9f", "03", "c1", "77", "0a", "e5"} {
		put(t, a, id, 100, &waE2E.Message{Conversation: proto.String(id)})
		want += id
	}
	ids := func(rs []msgRow) (s string) {
		for _, r := range rs {
			s += r.id
		}
		return
	}
	if got := ids(a.store.history(group, "", 50)); got != want {
		t.Fatalf("all: %q, want %q", got, want)
	}
	if got := ids(a.store.history(group, "77", 2)); got != "03c1" {
		t.Fatalf("before 77: %q", got)
	}
	if m, _ := a.store.lastMsg(group); m.id != "e5" {
		t.Fatalf("last %q", m.id)
	}
	if m, _ := a.store.oldestMsg(group); m.id != "9f" {
		t.Fatalf("oldest %q", m.id)
	}
}

// Reading on the phone clears the unread count here, up to what was read.
func TestReadOnThePhone(t *testing.T) {
	a := testApp(t)
	a.store.upsertChat(group, "G", 100, 0, false)
	for i, id := range []string{"a", "b", "c"} {
		put(t, a, id, int64(100+i), &waE2E.Message{Conversation: proto.String(id)})
		a.store.bumpUnread(group, 1)
	}
	unread := func() int { c, _ := a.store.chat(group); return c.unread }
	jid, _ := types.ParseJID(group)
	read := func(mine bool, ty types.ReceiptType, id string) {
		a.handle(&events.Receipt{MessageSource: types.MessageSource{Chat: jid, IsFromMe: mine, IsGroup: true}, MessageIDs: []string{id}, Type: ty})
	}
	read(false, types.ReceiptTypeRead, "c") // another member read it
	if unread() != 3 {
		t.Fatalf("someone else's reading: %d", unread())
	}
	read(true, types.ReceiptTypeReadSelf, "b")
	if unread() != 1 {
		t.Fatalf("read up to b: %d", unread())
	}
	read(true, types.ReceiptTypeRead, "a") // an older one, late
	if unread() != 1 {
		t.Fatalf("a late receipt: %d", unread())
	}
	a.handle(&events.MarkChatAsRead{JID: jid, Action: &waSyncAction.MarkChatAsReadAction{Read: proto.Bool(true),
		MessageRange: &waSyncAction.SyncActionMessageRange{LastMessageTimestamp: proto.Int64(102)}}})
	if unread() != 0 {
		t.Fatalf("marked as read: %d", unread())
	}
}
