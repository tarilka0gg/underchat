// Chats and messages: what WhatsApp sends turned into protocol events, and
// the protocol's commands done on WhatsApp.
package main

import (
	"context"
	"crypto/sha1"
	"encoding/hex"
	"errors"
	"image"
	_ "image/gif"
	_ "image/jpeg"
	_ "image/png"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/proto/waHistorySync"
	"go.mau.fi/whatsmeow/proto/waWeb"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	"google.golang.org/protobuf/proto"
)

func ctx15() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), 30*time.Second)
}

// A chat or person as one id: a person's hidden "LID" id becomes their
// phone-number id when it is known, so one chat doesn't show up twice.
func (a *app) canon(j types.JID) types.JID {
	j = j.ToNonAD()
	if j.Server == types.HiddenUserServer {
		if cli := a.client(); cli != nil && cli.Store.LIDs != nil {
			ctx, cancel := ctx15()
			pn, err := cli.Store.LIDs.GetPNForLID(ctx, j)
			cancel()
			if err == nil && !pn.IsEmpty() {
				return pn.ToNonAD()
			}
		}
	}
	return j
}

func (a *app) isMe(jid string) bool {
	cli := a.client()
	if cli == nil || cli.Store.ID == nil {
		return false
	}
	return jid == cli.Store.ID.ToNonAD().String() || (!cli.Store.LID.IsEmpty() && jid == cli.Store.LID.ToNonAD().String())
}

// Shown chats: people, groups; not status updates or channels.
func shownChat(j types.JID) bool {
	return (j.Server == types.DefaultUserServer || j.Server == types.GroupServer || j.Server == types.HiddenUserServer) &&
		j.User != "status"
}

// A person's name: from the address book, then what they call themselves,
// then their number.
func (a *app) personName(jid string) string {
	if a.isMe(jid) {
		if cli := a.client(); cli != nil && cli.Store.PushName != "" {
			return cli.Store.PushName
		}
		return "you"
	}
	j, err := types.ParseJID(jid)
	if err != nil {
		return jid
	}
	if cli := a.client(); cli != nil && cli.Store.Contacts != nil { // nil until linked
		ctx, cancel := ctx15()
		c, err := cli.Store.Contacts.GetContact(ctx, j)
		cancel()
		if err == nil && c.Found {
			for _, n := range []string{c.FullName, c.FirstName, c.BusinessName, c.PushName} {
				if n != "" {
					return n
				}
			}
		}
	}
	if n := a.store.name(jid); n != "" {
		return n
	}
	if j.Server == types.DefaultUserServer {
		return "+" + j.User
	}
	return j.User
}

func (a *app) chatTitle(c chatRow) string {
	j, _ := types.ParseJID(c.jid)
	if j.Server == types.GroupServer {
		if c.name != "" {
			return c.name
		}
		return "group"
	}
	if n := a.personName(c.jid); n != "" && !strings.HasPrefix(n, "+") {
		return n
	}
	if c.name != "" {
		return c.name
	}
	return a.personName(c.jid)
}

// The message event for a stored message.
func (a *app) msgEvent(r msgRow) map[string]any {
	from := a.personName(r.sender)
	if from == "+"+strings.Split(r.sender, "@")[0] && r.push != "" {
		from = r.push
	}
	ev := map[string]any{"ev": "message", "chat": r.chat, "id": r.id, "from": from, "mine": r.fromMe,
		"text": text(r.msg), "time": r.ts, "sender": r.sender, "edited": r.edited,
		"reactions": a.store.reactions(r.chat, r.id, func(s string) bool { return a.isMe(s) })}
	if md := mediaOf(r); md != nil {
		a.addPaths(md)
		ev["media"] = md
	}
	if fw, from, where := forwardOf(r.msg); fw {
		ev["forwarded"] = from
		if where != "" {
			ev["forwarded_avatar"] = "p:" + where
		}
	}
	if r.fromMe && r.status != "" {
		// ours: sent, delivered to their phone, read (none when we never
		// learned how far it got: older messages)
		ev["status"] = r.status
	}
	// a poll: its question and options (votes are encrypted to the poll's
	// author's phone: voting stays there)
	if p := pollOf(r.msg); p != nil {
		opts := []map[string]any{}
		for i, o := range p.GetOptions() {
			opts = append(opts, map[string]any{"id": strconv.Itoa(i), "text": o.GetOptionName(), "votes": 0, "percent": 0, "mine": false})
		}
		ev["poll"] = map[string]any{"question": p.GetName(), "options": opts, "total": 0, "multiple": p.GetSelectableOptionsCount() != 1, "readonly": true}
		ev["text"] = ""
	}
	// every message carries its sender's picture (yours too), as on Telegram
	ev["avatar"] = "p:" + r.sender
	if c := replyOf(r.msg); c != nil {
		ev["reply_to"] = c.GetStanzaID()
		if q := c.GetQuotedMessage(); q != nil {
			ev["quote"] = text(q)
		}
	}
	return ev
}

func (a *app) emitChat(jid string) {
	c, ok := a.store.chat(jid)
	if !ok {
		return
	}
	order := c.ts
	if c.archived {
		order = 0
	}
	ev := map[string]any{"ev": "chat", "id": c.jid, "title": a.chatTitle(c), "order": order, "unread": c.unread, "photo": "p:" + c.jid}
	if strings.HasSuffix(c.jid, "@newsletter") {
		// a WhatsApp channel: the list's channels section
		ev["channel"] = true
	}
	if rows := a.shown(jid, "", 1); len(rows) > 0 {
		m := rows[0]
		e := a.msgEvent(m)
		ev["last"] = map[string]any{"id": m.id, "from": e["from"], "text": lastText(m), "time": m.ts, "mine": m.fromMe}
	}
	emit(ev)
}

// again: a second version of a message that is here already.
func (a *app) again(r msgRow) bool {
	of := copyOf(r.msg)
	if of == "" {
		return false
	}
	_, ok := a.store.getMsg(r.chat, of)
	return ok
}

// shown: a chat's history without what is not shown: up to `limit` messages
// older than `before`, oldest first.
func (a *app) shown(chat, before string, limit int) []msgRow {
	var out []msgRow
	for len(out) < limit {
		want := limit - len(out)
		rows := a.store.history(chat, before, want)
		if len(rows) == 0 {
			break
		}
		before = rows[0].id
		short := len(rows) < want
		rows = slices.DeleteFunc(rows, a.again)
		out = append(rows, out...)
		if short {
			break
		}
	}
	return out
}

// The chat list's one line for a message.
func lastText(m msgRow) string {
	t := text(m.msg)
	if t != "" {
		return t
	}
	return map[string]string{"photo": "📷 photo", "video": "🎥 video", "gif": "GIF", "round": "🎥 video message",
		"sticker": "sticker", "voice": "🎤 voice message", "audio": "🎵 audio"}[kindOf(m.msg)]
}

// onReady: every chat, then group names and presence in the background.
func (a *app) onReady() {
	for _, c := range a.store.chats() {
		a.emitChat(c.jid)
	}
	go func() {
		cli := a.client()
		if cli == nil {
			return
		}
		ctx, cancel := ctx15()
		defer cancel()
		a.goOnline()
		groups, err := cli.GetJoinedGroups(ctx)
		if err != nil {
			a.log.Warnf("groups: %v", err)
			return
		}
		for _, g := range groups {
			a.store.upsertChat(g.JID.String(), g.Name, 0, -1, a.archived(g.JID.String()))
			a.emitChat(g.JID.String())
		}
	}()
}

func (a *app) archived(jid string) bool {
	c, _ := a.store.chat(jid)
	return c.archived
}

// A message from WhatsApp (new, or from history): stored; true when it
// is a message to show.
func (a *app) take(e *events.Message) (msgRow, bool) {
	chat := a.canon(e.Info.Chat)
	if !shownChat(chat) {
		return msgRow{}, false
	}
	sender := a.canon(e.Info.Sender)
	m := e.Message
	switch {
	case m.GetReactionMessage() != nil:
		r := m.GetReactionMessage()
		target := r.GetKey().GetID()
		a.store.setReaction(chat.String(), target, sender.String(), r.GetText())
		emit(map[string]any{"ev": "reactions", "chat": chat.String(), "message": target,
			"reactions": a.store.reactions(chat.String(), target, func(s string) bool { return a.isMe(s) })})
		return msgRow{}, false
	case m.GetProtocolMessage() != nil:
		p := m.GetProtocolMessage()
		target := p.GetKey().GetID()
		switch p.GetType() {
		case waE2E.ProtocolMessage_REVOKE:
			a.store.deleteMsg(chat.String(), target)
			emit(map[string]any{"ev": "deleted", "chat": chat.String(), "ids": []string{target}})
			a.emitChat(chat.String())
		case waE2E.ProtocolMessage_MESSAGE_EDIT:
			if old, ok := a.store.getMsg(chat.String(), target); ok && p.GetEditedMessage() != nil {
				old.msg, old.edited = p.GetEditedMessage(), true
				a.store.putMsg(old)
				emit(a.msgEvent(old))
			}
		}
		return msgRow{}, false
	case m.GetSecretEncryptedMessage().GetSecretEncType() == waE2E.SecretEncryptedMessage_MESSAGE_EDIT:
		if a.secretEdit(chat.String(), e) {
			return msgRow{}, false
		}
	case isControl(m):
		return msgRow{}, false
	case m == nil && e.SourceWebMsg.GetMessageStubType() == waWeb.WebMessageInfo_REVOKE:
		// deleted before it came here
		return msgRow{}, false
	}
	if e.IsViewOnce {
		// whatsmeow took the wrapper off
		m = &waE2E.Message{ViewOnceMessageV2: &waE2E.FutureProofMessage{Message: m}}
	}
	if e.Info.PushName != "" && !e.Info.IsFromMe {
		a.store.setName(sender.String(), e.Info.PushName)
	}
	r := msgRow{chat: chat.String(), id: e.Info.ID, sender: sender.String(), fromMe: e.Info.IsFromMe,
		ts: e.Info.Timestamp.Unix(), push: e.Info.PushName, msg: m, edited: e.IsEdit}
	if a.again(r) {
		return msgRow{}, false
	}
	if text(m) == unknownText && kindOf(m) == "" {
		stub := ""
		if t := e.SourceWebMsg.GetMessageStubType(); t != waWeb.WebMessageInfo_UNKNOWN {
			stub = " (" + t.String() + ")"
		}
		a.log.Infof("message %s can't be shown yet: %s%s", r.id, kindNames(m), stub)
	}
	if err := a.store.putMsg(r); err != nil {
		a.log.Warnf("store message: %v", err)
	}
	return r, true
}

func (a *app) onMessage(e *events.Message) {
	r, ok := a.take(e)
	if !ok {
		return
	}
	a.store.upsertChat(r.chat, "", r.ts, -1, false)
	if !r.fromMe {
		a.store.bumpUnread(r.chat, 1)
	} else {
		a.store.bumpUnread(r.chat, 0)
	}
	ev := a.msgEvent(r)
	if a.notifies(e, r) {
		ev["notify"] = "text"
	}
	emit(ev)
	a.emitChat(r.chat)
}

// notifies: whether the user's WhatsApp settings let a new message notify.
func (a *app) notifies(e *events.Message, r msgRow) bool {
	if r.fromMe || r.edited || a.archived(r.chat) {
		return false
	}
	cli := a.client()
	if cli == nil {
		return false
	}
	ctx, cancel := ctx15()
	defer cancel()
	// (kept under the number or the hidden id, whichever the phone used)
	for _, j := range []types.JID{e.Info.Chat.ToNonAD(), a.canon(e.Info.Chat), e.Info.RecipientAlt.ToNonAD(), e.Info.SenderAlt.ToNonAD()} {
		if j.IsEmpty() || (e.Info.IsGroup && j.Server != types.GroupServer) {
			continue
		}
		if s, err := cli.Store.ChatSettings.GetChatSettings(ctx, j); err == nil && s.MutedUntil.After(time.Now()) {
			// a muted group still tells when it is to us
			return e.Info.IsGroup && a.toMe(r.msg)
		}
	}
	return true
}

// toMe: the message names us or answers one of ours.
func (a *app) toMe(m *waE2E.Message) bool {
	c := replyOf(m)
	if c == nil {
		c = unwrap(m).GetExtendedTextMessage().GetContextInfo()
	}
	mine := func(s string) bool {
		j, err := types.ParseJID(s)
		return err == nil && a.isMe(j.ToNonAD().String())
	}
	return slices.ContainsFunc(c.GetMentionedJID(), mine) || (c.GetStanzaID() != "" && mine(c.GetParticipant()))
}

// secretEdit: a message changed with an edit that is encrypted once more;
// true when that could be read and done.
func (a *app) secretEdit(chat string, e *events.Message) bool {
	cli := a.client()
	target := e.Message.GetSecretEncryptedMessage().GetTargetMessageKey().GetID()
	old, ok := a.store.getMsg(chat, target)
	if cli == nil || !ok {
		return false
	}
	ctx, cancel := ctx15()
	defer cancel()
	m, err := cli.DecryptSecretEncryptedMessage(ctx, e)
	if err != nil {
		a.log.Warnf("edit of %s: %v", target, err)
		return false
	}
	if in := unwrap(m).GetProtocolMessage().GetEditedMessage(); in != nil {
		m = in
	}
	if text(m) == unknownText && kindOf(m) == "" {
		a.log.Infof("edit of %s can't be shown yet: %s", target, kindNames(m))
		return false
	}
	old.msg, old.edited = m, true
	a.store.putMsg(old)
	emit(a.msgEvent(old))
	return true
}

// onUnavailable: WhatsApp gives view-once messages to the phone alone, and
// only says here that there was one.
func (a *app) onUnavailable(e *events.UndecryptableMessage) {
	if e.UnavailableType != events.UnavailableTypeViewOnce {
		return
	}
	if _, ok := a.store.getMsg(a.canon(e.Info.Chat).String(), e.Info.ID); ok {
		return
	}
	a.onMessage(&events.Message{Info: e.Info, Message: &waE2E.Message{}, IsViewOnce: true})
}

// History from the phone: once after linking, then on request.
func (a *app) onHistory(h *waHistorySync.HistorySync) {
	cli := a.client()
	if cli == nil || h == nil {
		return
	}
	for _, p := range h.GetPushnames() {
		a.store.setName(p.GetID(), p.GetPushname())
	}
	onDemand := h.GetSyncType() == waHistorySync.HistorySync_ON_DEMAND
	for _, conv := range h.GetConversations() {
		j, err := types.ParseJID(conv.GetID())
		if err != nil {
			continue
		}
		chat := a.canon(j)
		if !shownChat(chat) {
			continue
		}
		name := conv.GetName()
		if name == "" {
			name = conv.GetDisplayName()
		}
		ts := int64(max(conv.GetConversationTimestamp(), conv.GetLastMsgTimestamp()))
		unread := -1
		if !onDemand {
			unread = int(conv.GetUnreadCount())
		}
		a.store.upsertChat(chat.String(), name, ts, unread, conv.GetArchived())
		a.mu.Lock()
		asked := a.asked[chat.String()]
		a.mu.Unlock()
		// the phone lists the newest first; kept in the order they were written
		msgs := conv.GetMessages()
		if n := len(msgs); n > 1 && msgs[0].GetMessage().GetMessageTimestamp() > msgs[n-1].GetMessage().GetMessageTimestamp() {
			slices.Reverse(msgs)
		}
		for _, hm := range msgs {
			wm := hm.GetMessage()
			e, err := cli.ParseWebMessage(j, wm)
			if err != nil {
				continue
			}
			r, ok := a.take(e)
			if !ok {
				continue
			}
			// ours from before: how far each got, as the phone knows it
			if r.fromMe {
				switch wm.GetStatus() {
				case waWeb.WebMessageInfo_SERVER_ACK:
					a.store.setStatus(r.chat, r.id, "sent")
				case waWeb.WebMessageInfo_DELIVERY_ACK:
					a.store.setStatus(r.chat, r.id, "delivered")
				case waWeb.WebMessageInfo_READ, waWeb.WebMessageInfo_PLAYED:
					a.store.setStatus(r.chat, r.id, "read")
				}
			}
			for _, re := range wm.GetReactions() {
				who := re.GetKey().GetParticipant()
				if re.GetKey().GetFromMe() {
					who = cli.Store.ID.ToNonAD().String()
				} else if who == "" {
					who = r.chat
				}
				if wj, err := types.ParseJID(who); err == nil {
					a.store.setReaction(r.chat, r.id, a.canon(wj).String(), re.GetText())
				}
			}
			if asked {
				emit(a.msgEvent(r))
			}
		}
		// (asked by a script alone: only kept, or an open window would show
		// them without the ones between)
		if asked {
			emit(map[string]any{"ev": "history_done", "chat": chat.String()})
		}
		a.emitChat(chat.String())
	}
}

func (a *app) cmdHistory(chat, before string, limit int, id string) {
	if limit <= 0 {
		limit = 50
	}
	rows := a.shown(chat, before, limit)
	for _, r := range rows {
		emit(answer(id, a.msgEvent(r)))
	}
	cli := a.client()
	j, err := types.ParseJID(chat)
	// fewer than asked: ask the phone for older ones (they come later)
	var oldest msgRow
	ask := false
	if cli != nil && err == nil && len(rows) < limit {
		if o, ok := a.store.oldestMsg(chat); ok {
			a.mu.Lock()
			ask = a.requested[chat] != o.id
			a.requested[chat] = o.id
			a.mu.Unlock()
			oldest = o
		}
	}
	done := answer(id, map[string]any{"ev": "history_done", "chat": chat})
	if id != "" && ask {
		done["note"] = "that is all this computer has; older messages were asked from your phone, try again in a moment"
	}
	if id == "" {
		// a window: what the phone sends later goes to it
		a.mu.Lock()
		a.asked[chat] = true
		a.mu.Unlock()
	}
	emit(done)
	if cli == nil || err != nil {
		return
	}
	if id == "" && j.Server == types.DefaultUserServer {
		a.mu.Lock()
		a.watched[chat] = true
		a.mu.Unlock()
		go a.subscribe(j)
	}
	if ask {
		sender, _ := types.ParseJID(oldest.sender)
		info := &types.MessageInfo{MessageSource: types.MessageSource{Chat: j, Sender: sender, IsFromMe: oldest.fromMe, IsGroup: j.Server == types.GroupServer},
			ID: oldest.id, Timestamp: time.Unix(oldest.ts, 0)}
		go func() {
			ctx, cancel := ctx15()
			defer cancel()
			_, err := cli.SendPeerMessage(ctx, cli.BuildHistorySyncRequest(info, 50))
			if err != nil {
				a.log.Warnf("history request: %v", err)
			}
		}()
	}
}

// cmdSearch: messages kept here that contain query, in a chat or ("") all.
func (a *app) cmdSearch(chat, query string, limit int, id string) {
	if limit <= 0 {
		limit = 50
	}
	q := strings.ToLower(query)
	rows, err := a.store.search(chat, limit, func(r msgRow) bool {
		in := text(r.msg)
		for _, o := range pollOf(r.msg).GetOptions() {
			in += "\n" + o.GetOptionName()
		}
		return strings.Contains(strings.ToLower(in), q) && !a.again(r)
	})
	if err != nil {
		emitErrFor(id, "search: %v", err)
		return
	}
	for _, r := range rows {
		emit(answer(id, a.msgEvent(r)))
	}
	emit(answer(id, map[string]any{"ev": "search_done", "note": "searched the messages this computer has; WhatsApp keeps the rest on your phone"}))
}

func jidOf(s string) (types.JID, bool) {
	j, err := types.ParseJID(s)
	return j, err == nil && !j.IsEmpty()
}

// A reply's context: the answered message, its sender and content.
func (a *app) replyContext(chat, replyTo string) *waE2E.ContextInfo {
	if replyTo == "" {
		return nil
	}
	q, ok := a.store.getMsg(chat, replyTo)
	if !ok {
		return nil
	}
	ci := &waE2E.ContextInfo{StanzaID: proto.String(q.id), QuotedMessage: unwrap(q.msg)}
	if strings.HasSuffix(chat, "@"+types.GroupServer) || !q.fromMe {
		ci.Participant = proto.String(q.sender)
	}
	if q.fromMe {
		if cli := a.client(); cli != nil {
			ci.Participant = proto.String(cli.Store.ID.ToNonAD().String())
		}
	}
	return ci
}

// send puts a message out and shows it (WhatsApp doesn't echo our own).
func (a *app) send(chat string, m *waE2E.Message, id string) {
	cli := a.client()
	j, ok := jidOf(chat)
	if cli == nil || !ok {
		emitErrFor(id, "not connected")
		return
	}
	ctx, cancel := ctx15()
	defer cancel()
	resp, err := cli.SendMessage(ctx, j, m)
	if err != nil {
		emitErrFor(id, "not sent: %v", err)
		return
	}
	r := msgRow{chat: chat, id: resp.ID, sender: cli.Store.ID.ToNonAD().String(), fromMe: true, ts: resp.Timestamp.Unix(), msg: m, status: "sent"}
	a.store.putMsg(r)
	a.store.setStatus(chat, resp.ID, "sent")
	a.store.upsertChat(chat, "", r.ts, 0, false)
	emit(a.msgEvent(r))
	if id != "" {
		emit(answer(id, map[string]any{"ev": "sent", "chat": chat, "message": r.id}))
	}
	a.emitChat(chat)
}

// onReceipt: our messages delivered to the other phone, or read there.
// Or our own, from the phone: a chat read there.
func (a *app) onReceipt(e *events.Receipt) {
	st := ""
	if e.IsFromMe {
		if e.Type == types.ReceiptTypeRead || e.Type == types.ReceiptTypeReadSelf {
			chat, ts := a.canon(e.Chat).String(), int64(0)
			for _, id := range e.MessageIDs {
				if m, ok := a.store.getMsg(chat, id); ok {
					ts = max(ts, m.ts)
				}
			}
			a.readElsewhere(chat, ts)
		}
		return
	}
	switch e.Type {
	case types.ReceiptTypeDelivered:
		st = "delivered"
	case types.ReceiptTypeRead, types.ReceiptTypePlayed:
		st = "read"
	default:
		return
	}
	// as messages are kept: by phone number when WhatsApp names the chat by
	// its hidden id (LID)
	chat := a.canon(e.Chat).String()
	var ids []string
	for _, id := range e.MessageIDs {
		if a.store.setStatus(chat, id, st) {
			ids = append(ids, id)
		}
	}
	if len(ids) > 0 {
		emit(map[string]any{"ev": "status", "chat": chat, "ids": ids, "status": st})
	}
}

// onMarkRead: a chat marked as read on the phone.
func (a *app) onMarkRead(e *events.MarkChatAsRead) {
	if !e.Action.GetRead() {
		return
	}
	ts := e.Action.GetMessageRange().GetLastMessageTimestamp()
	if ts == 0 && !e.Timestamp.IsZero() {
		ts = e.Timestamp.Unix()
	}
	a.readElsewhere(a.canon(e.JID).String(), ts)
}

func (a *app) readElsewhere(chat string, ts int64) {
	if ts > 0 && a.store.readUpTo(chat, ts) {
		a.emitChat(chat)
	}
}

// mention is someone picked with @: the text put in the line ("@Nick")
// and who it is.
type mention struct {
	Text string `json:"text"`
	ID   string `json:"id"`
}

// withMentions turns each picked "@Name" (in order) into WhatsApp's
// "@<number>", and lists who is mentioned.
func withMentions(txt string, ms []mention) (string, []string) {
	var out strings.Builder
	var jids []string
	rest := txt
	for _, m := range ms {
		j, ok := jidOf(m.ID)
		if m.Text == "" || !ok {
			continue
		}
		i := strings.Index(rest, m.Text)
		if i < 0 {
			continue
		}
		out.WriteString(rest[:i])
		out.WriteString("@" + j.User)
		rest = rest[i+len(m.Text):]
		jids = append(jids, j.String())
	}
	out.WriteString(rest)
	return out.String(), jids
}

func (a *app) cmdSend(chat, txt, replyTo string, ms []mention, id string) {
	txt, jids := withMentions(txt, ms)
	ci := a.replyContext(chat, replyTo)
	if len(jids) > 0 {
		if ci == nil {
			ci = &waE2E.ContextInfo{}
		}
		ci.MentionedJID = jids
	}
	if ci != nil {
		a.send(chat, &waE2E.Message{ExtendedTextMessage: &waE2E.ExtendedTextMessage{Text: proto.String(txt), ContextInfo: ci}}, id)
		return
	}
	a.send(chat, &waE2E.Message{Conversation: proto.String(txt)}, id)
}

// cmdMembers: who in the chat matches query (for @), a "members" event.
func (a *app) cmdMembers(chat, query string) {
	cli := a.client()
	j, ok := jidOf(chat)
	if cli == nil || !ok {
		return
	}
	var ids []string
	if j.Server == types.GroupServer {
		ctx, cancel := ctx15()
		defer cancel()
		g, err := cli.GetGroupInfo(ctx, j)
		if err != nil {
			return
		}
		me := cli.Store.ID.ToNonAD().User
		for _, p := range g.Participants {
			if p.JID.User == me || p.PhoneNumber.User == me {
				continue
			}
			ids = append(ids, p.JID.ToNonAD().String())
		}
	} else {
		ids = []string{j.ToNonAD().String()}
	}
	q := strings.ToLower(query)
	people := []map[string]any{}
	for _, id := range ids {
		name := a.personName(id)
		if q != "" && !strings.Contains(strings.ToLower(name), q) {
			continue
		}
		people = append(people, map[string]any{"id": id, "name": name, "avatar": "p:" + id})
		if len(people) == 20 {
			break
		}
	}
	emit(map[string]any{"ev": "members", "chat": chat, "query": query, "people": people})
}

func (a *app) cmdSendFile(chat, path, caption, replyTo, id string) {
	cli := a.client()
	if cli == nil {
		emitErrFor(id, "not connected")
		return
	}
	data, err := os.ReadFile(path)
	if err != nil {
		emitErrFor(id, "can't read %s: %v", path, err)
		return
	}
	mime := http.DetectContentType(data)
	lower := strings.ToLower(path)
	kind := whatsmeow.MediaDocument
	switch {
	case strings.HasPrefix(mime, "image/") && mime != "image/gif":
		kind = whatsmeow.MediaImage
	case strings.HasPrefix(mime, "video/") || strings.HasSuffix(lower, ".mp4") || strings.HasSuffix(lower, ".mov"):
		kind = whatsmeow.MediaVideo
		if mime == "application/octet-stream" {
			mime = "video/mp4"
		}
	case strings.HasPrefix(mime, "audio/") || strings.HasSuffix(lower, ".ogg") || strings.HasSuffix(lower, ".mp3") || strings.HasSuffix(lower, ".m4a"):
		kind = whatsmeow.MediaAudio
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	up, err := cli.Upload(ctx, data, kind)
	if err != nil {
		emitErrFor(id, "upload failed: %v", err)
		return
	}
	ci := a.replyContext(chat, replyTo)
	n := uint64(len(data))
	m := &waE2E.Message{}
	switch kind {
	case whatsmeow.MediaImage:
		im := &waE2E.ImageMessage{Caption: proto.String(caption), Mimetype: proto.String(mime), URL: &up.URL, DirectPath: &up.DirectPath,
			MediaKey: up.MediaKey, FileEncSHA256: up.FileEncSHA256, FileSHA256: up.FileSHA256, FileLength: &n, ContextInfo: ci}
		if cfg, _, err := image.DecodeConfig(strings.NewReader(string(data))); err == nil {
			im.Width, im.Height = proto.Uint32(uint32(cfg.Width)), proto.Uint32(uint32(cfg.Height))
		}
		m.ImageMessage = im
	case whatsmeow.MediaVideo:
		m.VideoMessage = &waE2E.VideoMessage{Caption: proto.String(caption), Mimetype: proto.String(mime), URL: &up.URL, DirectPath: &up.DirectPath,
			MediaKey: up.MediaKey, FileEncSHA256: up.FileEncSHA256, FileSHA256: up.FileSHA256, FileLength: &n, ContextInfo: ci}
	case whatsmeow.MediaAudio:
		m.AudioMessage = &waE2E.AudioMessage{Mimetype: proto.String(mime), URL: &up.URL, DirectPath: &up.DirectPath,
			MediaKey: up.MediaKey, FileEncSHA256: up.FileEncSHA256, FileSHA256: up.FileSHA256, FileLength: &n, ContextInfo: ci}
	default:
		name := filepath.Base(path)
		m.DocumentMessage = &waE2E.DocumentMessage{Caption: proto.String(caption), Mimetype: proto.String(mime), URL: &up.URL, DirectPath: &up.DirectPath,
			MediaKey: up.MediaKey, FileEncSHA256: up.FileEncSHA256, FileSHA256: up.FileSHA256, FileLength: &n, ContextInfo: ci,
			FileName: &name, Title: &name}
	}
	a.send(chat, m, id)
}

// cmdRead marks a chat read up to a message.
func (a *app) cmdRead(chat, id string) {
	a.store.bumpUnread(chat, 0)
	a.emitChat(chat)
	cli := a.client()
	r, ok := a.store.getMsg(chat, id)
	if cli == nil || !ok || r.fromMe {
		return
	}
	j, _ := jidOf(chat)
	s, _ := jidOf(r.sender)
	go func() {
		ctx, cancel := ctx15()
		defer cancel()
		cli.MarkRead(ctx, []types.MessageID{id}, time.Now(), j, s)
	}()
}

func (a *app) cmdEdit(chat, id, txt string) {
	cli := a.client()
	r, ok := a.store.getMsg(chat, id)
	j, okj := jidOf(chat)
	if cli == nil || !ok || !okj {
		emitErr("can't change that message")
		return
	}
	var content *waE2E.Message
	if kindOf(r.msg) != "" || unwrap(r.msg).GetDocumentMessage() != nil {
		content = proto.Clone(unwrap(r.msg)).(*waE2E.Message)
		if !withCaption(content, txt) {
			emitErr("this message can't be changed")
			return
		}
	} else {
		content = &waE2E.Message{Conversation: proto.String(txt)}
	}
	ctx, cancel := ctx15()
	defer cancel()
	if _, err := cli.SendMessage(ctx, j, cli.BuildEdit(j, id, content)); err != nil {
		emitErr("not changed: %v", err)
		return
	}
	r.msg, r.edited = content, true
	a.store.putMsg(r)
	emit(a.msgEvent(r))
}

func (a *app) cmdDelete(chat, id string) {
	cli := a.client()
	r, ok := a.store.getMsg(chat, id)
	j, okj := jidOf(chat)
	if cli == nil || !ok || !okj {
		emitErr("can't delete that message")
		return
	}
	sender := types.EmptyJID
	if !r.fromMe {
		sender, _ = jidOf(r.sender)
	}
	ctx, cancel := ctx15()
	defer cancel()
	if _, err := cli.SendMessage(ctx, j, cli.BuildRevoke(j, sender, id)); err != nil {
		emitErr("not deleted: %v", err)
		return
	}
	a.store.deleteMsg(chat, id)
	emit(map[string]any{"ev": "deleted", "chat": chat, "ids": []string{id}})
	a.emitChat(chat)
}

func (a *app) cmdReact(chat, id, emoji string, on bool) {
	cli := a.client()
	r, ok := a.store.getMsg(chat, id)
	j, okj := jidOf(chat)
	if cli == nil || !ok || !okj {
		return
	}
	sender, _ := jidOf(r.sender)
	if r.fromMe {
		sender = cli.Store.ID.ToNonAD()
	}
	if !on {
		emoji = ""
	}
	ctx, cancel := ctx15()
	defer cancel()
	if _, err := cli.SendMessage(ctx, j, cli.BuildReaction(j, sender, id, emoji)); err != nil {
		emitErr("reaction not sent: %v", err)
		return
	}
	me := cli.Store.ID.ToNonAD().String()
	a.store.setReaction(chat, id, me, emoji)
	emit(map[string]any{"ev": "reactions", "chat": chat, "message": id,
		"reactions": a.store.reactions(chat, id, func(s string) bool { return a.isMe(s) })})
}

func (a *app) cmdInfo(chat string) {
	cli := a.client()
	j, ok := jidOf(chat)
	if cli == nil || !ok {
		return
	}
	go func() {
		ctx, cancel := ctx15()
		defer cancel()
		if j.Server == types.GroupServer {
			g, err := cli.GetGroupInfo(ctx, j)
			if err != nil {
				return
			}
			emit(map[string]any{"ev": "info", "chat": chat, "text": g.Topic, "members": len(g.Participants)})
			return
		}
		u, err := cli.GetUserInfo(ctx, []types.JID{j})
		if err != nil {
			return
		}
		emit(map[string]any{"ev": "info", "chat": chat, "text": u[j].Status})
	}()
}

// onDisk: where a file is kept, without its ending, and the whole path when
// it is there.
func (a *app) onDisk(file string) (base, path string) {
	sum := sha1.Sum([]byte(file))
	base = filepath.Join(a.dir, "files", hex.EncodeToString(sum[:8]))
	for _, e := range []string{".jpg", ".png", ".webp", ".mp4", ".ogg", ".mp3", ".m4a", ".gif", ".pdf", ".bin"} {
		if _, err := os.Stat(base + e); err == nil {
			return base, base + e
		}
	}
	return base, ""
}

// addPaths puts "path" beside each file id of a media object that is on disk.
func (a *app) addPaths(md map[string]any) {
	if f, _ := md["file"].(string); f != "" {
		if _, p := a.onDisk(f); p != "" {
			md["path"] = p
		}
	}
	for _, k := range []string{"play", "anim"} {
		if in, ok := md[k].(map[string]any); ok {
			a.addPaths(in)
		}
	}
}

// cmdDownload puts a file on disk and says where: media, previews,
// profile pictures.
func (a *app) cmdDownload(file string) {
	base, path := a.onDisk(file)
	if path != "" {
		emit(map[string]any{"ev": "file", "file": file, "path": path})
		return
	}
	os.MkdirAll(filepath.Dir(base), 0o700)
	a.mu.Lock()
	if a.fetching[file] {
		a.mu.Unlock()
		return
	}
	a.fetching[file] = true
	a.mu.Unlock()
	go func() {
		defer func() { a.mu.Lock(); delete(a.fetching, file); a.mu.Unlock() }()
		data, ext, err := a.fetch(file)
		if err != nil || len(data) == 0 {
			if err != nil {
				a.log.Infof("download %s: %v", file, err)
			}
			return
		}
		path := base + ext
		tmp := path + ".part"
		if os.WriteFile(tmp, data, 0o600) != nil || os.Rename(tmp, path) != nil {
			return
		}
		emit(map[string]any{"ev": "file", "file": file, "path": path})
	}()
}

func (a *app) fetch(file string) ([]byte, string, error) {
	cli := a.client()
	if cli == nil {
		return nil, "", nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()
	kind, rest, _ := strings.Cut(file, ":")
	if kind == "p" {
		j, ok := jidOf(rest)
		if !ok || j.User == "0" {
			return nil, "", nil
		}
		a.mu.Lock()
		none := a.noPicture[rest]
		a.mu.Unlock()
		if none {
			return nil, "", nil
		}
		// WhatsApp knows people by their hidden id now: ask with that first
		var info *types.ProfilePictureInfo
		var err error
		tries := []types.JID{j}
		if j.Server == types.DefaultUserServer {
			if lid, e := cli.Store.LIDs.GetLIDForPN(ctx, j); e == nil && !lid.IsEmpty() {
				tries = []types.JID{lid, j}
			}
		}
	found:
		for _, t := range tries {
			// the small preview, else the full picture
			for _, preview := range []bool{true, false} {
				info, err = cli.GetProfilePictureInfo(ctx, t, &whatsmeow.GetProfilePictureParams{Preview: preview})
				if err == nil && info != nil && info.URL != "" {
					break found
				}
			}
		}
		if err != nil || info == nil || info.URL == "" {
			// only a real "none" or "hidden" is remembered, not a timeout
			if errors.Is(err, whatsmeow.ErrProfilePictureNotSet) || errors.Is(err, whatsmeow.ErrProfilePictureUnauthorized) || (err == nil && (info == nil || info.URL == "")) {
				a.mu.Lock()
				a.noPicture[rest] = true
				a.mu.Unlock()
			}
			return nil, "", err
		}
		req, _ := http.NewRequestWithContext(ctx, http.MethodGet, info.URL, nil)
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			return nil, "", err
		}
		defer resp.Body.Close()
		b, err := io.ReadAll(io.LimitReader(resp.Body, 8<<20))
		return b, ".jpg", err
	}
	chat, id, _ := strings.Cut(rest, "|")
	r, ok := a.store.getMsg(chat, id)
	if !ok {
		return nil, "", nil
	}
	if kind == "t" {
		return thumbnail(r.msg), ".jpg", nil
	}
	d, e := downloadable(r.msg)
	dm, ok := d.(whatsmeow.DownloadableMessage)
	if !ok {
		return nil, "", nil
	}
	b, err := cli.Download(ctx, dm)
	return b, e, err
}

// goOnline marks us online, which is what makes WhatsApp send who is
// online, when they were last seen and who is typing. It needs our name,
// which may come only after linking: then it is tried again when it does.
func (a *app) goOnline() {
	cli := a.client()
	if cli == nil {
		return
	}
	ctx, cancel := ctx15()
	defer cancel()
	if err := cli.SendPresence(ctx, types.PresenceAvailable); err != nil {
		a.log.Infof("online: %v (again when our name is known)", err)
		return
	}
	a.mu.Lock()
	first := !a.online
	a.online = true
	watched := make([]string, 0, len(a.watched))
	for c := range a.watched {
		watched = append(watched, c)
	}
	a.mu.Unlock()
	if first {
		a.log.Infof("online: subscribing to %d chats", len(watched))
	}
	for _, c := range watched {
		if j, ok := jidOf(c); ok {
			a.subscribe(j)
		}
	}
}

// subscribe asks for a person's online state, by phone id and hidden id.
func (a *app) subscribe(j types.JID) {
	cli := a.client()
	if cli == nil {
		return
	}
	ctx, cancel := ctx15()
	defer cancel()
	tries := []types.JID{j}
	if lid, err := cli.Store.LIDs.GetLIDForPN(ctx, j); err == nil && !lid.IsEmpty() {
		tries = append(tries, lid)
	}
	for _, t := range tries {
		if err := cli.SubscribePresence(ctx, t); err != nil {
			a.log.Infof("presence subscribe (%s): %v", t.Server, err)
		}
	}
}

// Typing / recording, and online state.
func (a *app) onChatPresence(e *events.ChatPresence) {
	chat := a.canon(e.Chat)
	user := a.canon(e.Sender)
	if a.isMe(user.String()) {
		return
	}
	action := ""
	if e.State == types.ChatPresenceComposing {
		action = "typing"
		if e.Media == types.ChatPresenceMediaAudio {
			action = "voice"
		}
	}
	emit(map[string]any{"ev": "action", "chat": chat.String(), "user": user.String(), "who": a.personName(user.String()), "action": action})
}

func (a *app) onPresence(e *events.Presence) {
	user := a.canon(e.From)
	a.mu.Lock()
	a.presences++
	if a.presences == 1 {
		a.log.Infof("presence: the first update came")
	}
	a.mu.Unlock()
	ev := map[string]any{"ev": "presence", "user": user.String(), "state": "online", "was": "0"}
	if e.Unavailable {
		ev["state"] = "recently"
		if !e.LastSeen.IsZero() {
			ev["state"], ev["was"] = "offline", strconv.FormatInt(e.LastSeen.Unix(), 10)
		}
	}
	emit(ev)
}
