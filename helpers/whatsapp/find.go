// find: people, groups, messages and files by words.
package main

import (
	"sort"
	"strings"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/types"
)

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

type person struct{ jid, title, sub string }

// peopleLike: those of the address book and of the chats here whose name or
// number has the words, by name.
func (a *app) peopleLike(query string) []person {
	q, num := strings.ToLower(query), digitsOf(query)
	if len(num) < 4 {
		num = ""
	}
	names := map[string][]string{}
	if cli := a.client(); cli != nil {
		ctx, cancel := ctx15()
		all, err := cli.Store.Contacts.GetAllContacts(ctx)
		cancel()
		if err == nil {
			for j, c := range all {
				// what someone in a group calls themselves is no contact
				if c.FullName == "" && c.FirstName == "" {
					continue
				}
				id := a.canon(j).String()
				names[id] = append(names[id], c.FullName, c.FirstName, c.BusinessName, c.PushName)
			}
		}
	}
	for _, c := range a.store.chats() {
		if j, ok := jidOf(c.jid); ok && (j.Server == types.DefaultUserServer || j.Server == types.HiddenUserServer) {
			names[c.jid] = append(names[c.jid], c.name)
		}
	}
	var out []person
	for id, ns := range names {
		j, ok := jidOf(id)
		if !ok || a.isMe(id) {
			continue
		}
		phone := ""
		if j.Server == types.DefaultUserServer {
			phone = j.User
		}
		hit := num != "" && strings.Contains(phone, num)
		title := a.personName(id)
		for _, n := range append(ns, title) {
			hit = hit || n != "" && strings.Contains(strings.ToLower(n), q)
		}
		if !hit {
			continue
		}
		p := person{jid: id, title: title}
		if phone != "" && title != "+"+phone {
			p.sub = "+" + phone
		}
		out = append(out, p)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].title != out[j].title {
			return out[i].title < out[j].title
		}
		return out[i].jid < out[j].jid
	})
	return out
}

// isFile: a document or a song, not a photo, video or voice message.
func isFile(m *waE2E.Message) bool {
	return unwrap(m).GetDocumentMessage() != nil || kindOf(m) == "audio"
}

func (a *app) cmdFind(query string, more bool, id string) {
	if id == "" {
		return
	}
	found := func(kind, chat, title, sub string) {
		emit(answer(id, map[string]any{"ev": "found", "kind": kind, "chat": chat, "title": title, "sub": sub, "photo": "p:" + chat}))
	}
	done := map[string]any{"ev": "find_done"}
	if more {
		// who has this number: WhatsApp is asked only for a whole one, once
		num := digitsOf(query)
		cli := a.client()
		if len(num) >= 7 && cli != nil {
			ctx, cancel := ctx15()
			rs, err := cli.IsOnWhatsApp(ctx, []string{"+" + num})
			cancel()
			if err != nil {
				done["note"] = "WhatsApp didn't say who has that number"
			}
			for _, r := range rs {
				if r.IsIn {
					j := a.canon(r.JID).String()
					found("person", j, a.personName(j), "+"+num)
				} else {
					done["note"] = "no WhatsApp account has that number (with the country code?)"
				}
			}
		}
		emit(answer(id, done))
		return
	}
	for i, p := range a.peopleLike(query) {
		if i == 20 {
			break
		}
		found("person", p.jid, p.title, p.sub)
	}
	q := strings.ToLower(query)
	for _, c := range a.store.chats() {
		if strings.HasSuffix(c.jid, "@"+types.GroupServer) && strings.Contains(strings.ToLower(c.name), q) {
			found("group", c.jid, a.chatTitle(c), "")
		}
	}
	// messages and files apart, so that many of one don't hide the other
	messages, files := 0, 0
	const most = 40
	_, err := a.store.search("", 1, func(r msgRow) bool {
		in := text(r.msg)
		for _, o := range pollOf(r.msg).GetOptions() {
			in += "\n" + o.GetOptionName()
		}
		if !strings.Contains(strings.ToLower(in), q) || a.again(r) {
			return false
		}
		kind, n := "messages", &messages
		if isFile(r.msg) {
			kind, n = "files", &files
		}
		if *n < most {
			*n++
			ev := a.msgEvent(r)
			ev["in"] = kind
			if c, ok := a.store.chat(r.chat); ok {
				ev["chat_title"] = a.chatTitle(c)
			}
			ev["chat_photo"] = "p:" + r.chat
			emit(answer(id, ev))
		}
		return messages >= most && files >= most
	})
	if err != nil {
		done["note"] = "WhatsApp: " + err.Error()
	}
	emit(answer(id, done))
}

// cmdNear: the messages around one, or those newer than one.
func (a *app) cmdNear(chat, around, after string, limit int, id string) {
	if limit <= 0 {
		limit = 50
	}
	for _, r := range a.near(chat, around, after, limit) {
		emit(answer(id, a.msgEvent(r)))
	}
	emit(answer(id, map[string]any{"ev": "history_done", "chat": chat}))
}

func (a *app) near(chat, around, after string, limit int) []msgRow {
	var out []msgRow
	at := after
	if around != "" {
		at, limit = around, limit/2
		out = a.shown(chat, around, limit)
		if r, ok := a.store.getMsg(chat, around); ok {
			out = append(out, r)
		}
	}
	for _, r := range a.store.newer(chat, at, limit) {
		if !a.again(r) {
			out = append(out, r)
		}
	}
	return out
}
