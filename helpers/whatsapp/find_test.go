package main

import (
	"testing"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"google.golang.org/protobuf/proto"
)

func TestNearAMessage(t *testing.T) {
	a := testApp(t)
	for i, id := range []string{"a", "b", "c", "d", "e", "f"} {
		// two of a second: the order they came in
		put(t, a, id, int64(100+i/2), &waE2E.Message{Conversation: proto.String(id)})
	}
	for _, c := range []struct {
		around, after string
		limit         int
		want          string
	}{{"c", "", 2, "bcd"}, {"a", "", 4, "abc"}, {"f", "", 4, "def"}, {"", "c", 2, "de"}, {"", "f", 9, ""}} {
		if got := shownIDs(a.near(group, c.around, c.after, c.limit)); got != c.want {
			t.Errorf("around %q after %q: %q, not %q", c.around, c.after, got, c.want)
		}
	}
}

func TestPeopleByNameAndNumber(t *testing.T) {
	a := testApp(t)
	a.store.upsertChat(ann, "Ann Лис", 5, 0, false)
	a.store.upsertChat(group, "Ann's group", 6, 0, false)
	a.store.upsertChat("15550100002@s.whatsapp.net", "", 7, 0, true)
	for q, want := range map[string]int{"лИс": 1, "+1 (555) 010": 2, "0100002": 1, "555": 2, "nobody": 0, "ann's": 0} {
		if got := a.peopleLike(q); len(got) != want {
			t.Errorf("%q: %v", q, got)
		}
	}
	for q, want := range map[string]string{"+38 (044) 555-01": "3804455501", "room 5": "", "": ""} {
		if got := digitsOf(q); got != want {
			t.Errorf("digits of %q: %q", q, got)
		}
	}
}

func TestFilesApartFromMessages(t *testing.T) {
	if !isFile(&waE2E.Message{DocumentMessage: &waE2E.DocumentMessage{FileName: proto.String("a.pdf")}}) {
		t.Error("a document is a file")
	}
	if isFile(&waE2E.Message{Conversation: proto.String("a.pdf")}) || isFile(&waE2E.Message{AudioMessage: &waE2E.AudioMessage{PTT: proto.Bool(true)}}) {
		t.Error("words and voice messages are not")
	}
}
