// The other messages of the protocol. Ported from Nova (MIT, see NOTICE).
package main

import (
	"regexp"
	"sort"
	"time"
)

const (
	msgStockRequest   = 319
	msgPeerKeys       = 321
	msgSessionsUp     = 323
	msgSession        = 305
	msgSendReply      = 74
	msgSharedIdentity = 291
)

// readStockRequest: the server runs out of this computer's one-time keys.
func readStockRequest(b []byte) (int64, int, error) {
	r := reader{b: b}
	token, n := r.i64(), r.u32()
	return token, int(min(n, (maxBody-12)/64)), r.err
}

func stockFrame(token int64, keys []preKey) frame {
	return newFrame(301, func(w *writer) {
		w.i64(token).u32(uint32(len(keys)))
		for _, k := range keys {
			w.raw(k.key.public).raw(k.ratchet.public)
		}
	})
}

// peerKeysQuery asks which devices of a person there is no session with.
func peerKeysQuery(member string, known []uint32) frame {
	return newFrame(320, func(w *writer) {
		sort.Slice(known, func(i, j int) bool { return known[i] < known[j] })
		w.str(member).u16(len(known))
		for _, id := range known {
			w.u32(id)
		}
	})
}

type peerKeys struct {
	status   int
	member   string
	identity []byte
	offers   []offer
	removed  []uint32
}

func readPeerKeys(b []byte) (*peerKeys, error) {
	r := &reader{b: b}
	p := &peerKeys{status: r.u8(), member: r.str(), identity: r.raw(32)}
	p.offers = list(r, 68, func() offer { return offer{r.u32(), r.raw(32), r.raw(32)} })
	p.removed = list(r, 4, r.u32)
	return p, r.err
}

func startFrame(member string, seq uint32, identity []byte, starts []sessionStart) frame {
	return newFrame(303, func(w *writer) {
		w.str(member).u32(seq).raw(identity).u32(uint32(len(starts)))
		for _, s := range starts {
			w.u32(s.id).raw(s.preKey).raw(s.ephemeral).raw(s.ratchet)
		}
	})
}

type incomingSession struct {
	token    int64
	member   string
	identity []byte
	start    sessionStart
}

func readSession(b []byte) (*incomingSession, error) {
	r := &reader{b: b}
	s := &incomingSession{token: r.i64(), member: r.str()}
	s.start.id = r.u32()
	s.identity = r.raw(32)
	s.start.preKey, s.start.ephemeral, s.start.ratchet = r.raw(32), r.raw(32), r.raw(32)
	return s, r.err
}

func sessionAck(token int64, taken bool) frame {
	return newFrame(324, func(w *writer) {
		w.i64(token)
		if taken {
			w.u32(0)
		} else {
			w.u32(1)
		}
	})
}

func sharedIdentityAck(token int64) frame {
	return newFrame(292, func(w *writer) { w.i64(token).u8(1) })
}

// sendReply: the server's answer to every message sent.
type sendReply struct {
	seq     uint32
	token   int64
	status  int
	problem bool
}

func readSendReply(b []byte) (sendReply, error) {
	r := reader{b: b}
	r.skip(20)
	s := sendReply{seq: r.u32() &^ encryptedSeq, token: r.i64(), status: r.u8()}
	inGroup := r.u32Or()
	r.strOr()
	s.problem = r.u16Or() == 1 && inGroup == 0
	return s, r.err
}

func (s sendReply) accepted() bool { return s.status == 1 && s.token != 0 }

// staleKeys: the person has other devices now; the message has to be
// encrypted again for those.
func (s sendReply) staleKeys() bool {
	switch s.status {
	case 8, 9, 10, 12, 13:
		return true
	}
	return s.problem
}

func sendReplyAck(udid []byte, token int64) frame {
	return newFrame(254, func(w *writer) { w.raw(udid).i64(token) })
}

// receivedAck: an incoming message is stored; the server repeats it until
// then.
func receivedAck(token int64, status int, why string) frame {
	return newFrame(76, func(w *writer) { w.i64(token).u16(0).u16(status).u16(0).str("").str("").str(why) })
}

// plainIn: a message without encryption: from bots, Viber itself,
// communities, and groups that have no key yet.
type plainIn struct {
	group        int64 // 0 in a direct chat
	groupName    string
	token        int64
	sender, name string
	at           int64
	timer        int
	own          bool
	c            wire
}

const (
	msgPlainDirect = 75
	msgPlainGroup  = 101
)

func readPlainDirect(b []byte) (*plainIn, error) {
	r := &reader{b: b}
	m := &plainIn{sender: r.str()}
	r.skip(20)
	m.token = r.i64()
	m.c.text = r.str()
	m.at = acceptedAt(m.token, r.ms())
	m.own = r.u32()&fromOwnDevice != 0
	r.u32Or()
	m.c.lon, m.c.lat, m.c.media = int32(r.u32Or()), int32(r.u32Or()), r.u8Or(0)
	m.c.bucket, m.c.download, m.c.thumb = r.strOr(), r.strOr(), r.bytesOr()
	m.name = r.strOr()
	r.i64Or()
	m.c.duration = r.u32Or()
	r.u32Or()
	m.c.info = r.strOr()
	r.u16Or()
	m.timer = int(r.u32Or())
	return m, r.err
}

func readPlainGroup(b []byte) (*plainIn, error) {
	r := &reader{b: b}
	r.skip(20)
	m := &plainIn{group: r.i64(), groupName: r.str(), token: r.i64(), sender: r.str()}
	m.c.text = r.str()
	m.at = acceptedAt(m.token, r.ms())
	m.own = r.u32()&fromOwnDevice != 0
	r.u32()
	m.name = r.str()
	r.i64Or()
	m.c.lon, m.c.lat, m.c.media = int32(r.u32Or()), int32(r.u32Or()), r.u8Or(0)
	m.c.bucket, m.c.download, m.c.thumb = r.strOr(), r.strOr(), r.bytesOr()
	m.c.duration = r.u32Or()
	r.u32Or()
	m.c.info = r.strOr()
	r.u32Or()
	r.u16Or()
	m.timer = int(r.u32Or())
	return m, r.err
}

// plainGroupFrame: a message to a community, which everybody may read.
func plainGroupFrame(udid []byte, group int64, seq uint32, c *wire, at int64) (frame, error) {
	f := newFrame(99, func(w *writer) {
		w.raw(udid).i64(group).u32(seq).str(c.text).i64(at / 1000).i32(c.lon).i32(c.lat).u8(c.media).i64(c.object)
		w.bytes(nil).u8(0).bytes(c.thumb).u32(c.duration).u32(0).str(c.info).str(c.download).str(c.bucket)
		w.u16(0).u32(0).i64(c.extraFlags).i64(c.clientMedia).str(c.mediaExtra).str(c.repliedMember).strs(c.mentioned)
		w.str(c.messageExtra).i64(0).u32(0)
	})
	return f, f.check()
}

// resendFrame asks a person to send again what could not be read.
func resendFrame(sender string, token int64, seq uint32) frame {
	return newFrame(845, func(w *writer) { w.u32(seq).str(sender).u16(1).bytes((&writer{}).i64(token).b) })
}

const msgResend = 847

// readResend: a person could not read these messages of this account.
func readResend(b []byte) (member string, token int64, messages []int64, err error) {
	r := &reader{b: b}
	member, token = r.str(), r.i64()
	messages = list(r, 10, func() int64 { in := reader{b: r.bytes()}; return in.i64() })
	return member, token, messages, r.err
}

func tokenAck(kind int, token int64) frame {
	return newFrame(kind, func(w *writer) { w.i64(token) })
}

func udidTokenAck(kind int, udid []byte, token int64) frame {
	return newFrame(kind, func(w *writer) { w.raw(udid).i64(token) })
}

// Reactions in groups; in direct chats they are messages. Votes in polls
// are reactions to the option.
const (
	msgReactionReply = 336
	msgReaction      = 337
)

func reactionFrame(udid []byte, group, token int64, sender, emoji, before string, seq uint32) frame {
	code, old := reactionCode(emoji), reactionCode(before)
	text := func(code int, s string) string {
		if code == 7 {
			return s
		}
		return ""
	}
	return reactionWire(udid, group, token, sender, seq, code, old, text(code, emoji), text(old, before), 0)
}

func voteFrame(udid []byte, group, option int64, sender string, on bool, seq uint32) frame {
	code := 0
	if on {
		code = 1
	}
	return reactionWire(udid, group, option, sender, seq, code, 1-code, "", "", 105)
}

func reactionWire(udid []byte, group, token int64, sender string, seq uint32, code, before int, text, textBefore string, media int64) frame {
	return newFrame(335, func(w *writer) {
		w.raw(udid).str(sender).i64(token).i64(group).u32(seq).u8(min(code, 1)).i64(time.Now().Unix()).i64(media)
		w.str("").i32(0).i32(int32(code)).i32(int32(before)).str(text).str(textBefore)
	})
}

type reactionIn struct {
	token, group, message int64
	member                string
	own                   bool
	emoji                 string // "" = taken back
	at                    int64
}

func readReaction(b []byte) (*reactionIn, error) {
	r := reader{b: b}
	x := &reactionIn{group: r.i64(), token: r.i64(), message: r.i64(), member: r.str()}
	x.own = r.u32()&fromOwnDevice != 0
	set := r.u8() != 0
	x.at = acceptedAt(x.token, r.ms())
	r.u32Or()
	code, before := int(r.u32Or()), r.u32Or()
	if code == 0 && before == 0 && set {
		code = 1 // old apps do not say which
	}
	x.emoji = reactionEmoji(code, r.strOr())
	return x, r.err
}

// What Viber offers by itself, by its numbers from 1; others go as text
// with the number 7.
var viberReactions = []string{"💜", "😄", "😮", "😢", "😡", "👍"}

func reactionCode(emoji string) int {
	if emoji == "" {
		return 0
	}
	for i, e := range viberReactions {
		if e == emoji {
			return i + 1
		}
	}
	return 7
}

func reactionEmoji(code int, text string) string {
	switch {
	case code == 0:
		return ""
	case text != "":
		return text
	case code >= 1 && code <= len(viberReactions):
		return viberReactions[code-1]
	}
	return viberReactions[0]
}

const (
	msgReceipt       = 85
	msgChatRead      = 166
	msgGroupRead     = 138
	msgReadReply     = 164
	msgGroupReadDone = 130
)

// receipt: a message of this account got there, or was read.
func readReceipt(b []byte) (token int64, read, wantsAck bool, err error) {
	r := reader{b: b}
	r.skip(20)
	token = r.i64()
	r.ms()
	r.u32Or()
	flags := r.u32Or()
	return token, flags&64 != 0, flags&512 == 0, r.err
}

func timerState(w *writer, timer bool) {
	if timer {
		w.u8(1).u32(1)
	} else {
		w.u8(0).u32(2)
	}
}

func chatReadFrame(udid []byte, member string, token int64, timer bool, seq uint32) frame {
	return newFrame(163, func(w *writer) {
		w.raw(udid).str(member).i64(token).u32(1).u16(0)
		timerState(w, timer)
		w.u32(seq).u32(1).u32(1)
	})
}

func groupReadFrame(udid []byte, group, token int64, senders []string, timer bool, seq uint32) frame {
	return newFrame(129, func(w *writer) {
		w.raw(udid).i64(group).u32(1).i64(token).u32(0)
		seen := map[string]bool{}
		var each []string
		for _, s := range senders {
			if !seen[s] {
				each = append(each, s)
			}
			seen[s] = true
		}
		sort.Strings(each)
		w.strs(each)
		timerState(w, timer)
		w.u32(seq)
	})
}

// readBy: whom the flags of a read chat mean.
func readBy(flags uint32) (self, others bool) {
	return flags == 1 || flags == 16, flags == 4 || flags == 16
}

const (
	msgDeletionReply = 361
	msgDeletion      = 362
)

func deleteFrame(udid []byte, member string, group, token int64, seq uint32) frame {
	return newFrame(360, func(w *writer) { w.raw(udid).u32(seq).str(member).i64(group).i64(token).u16(0).u8(0) })
}

const (
	msgTyping      = 43
	msgGroupTyping = 102
)

// People.

type person struct {
	member, encrypted, phone, name, photo string
}

const (
	msgLookupReply = 413
	msgBookUpdate  = 423
	msgPhoneBook   = 410
)

func lookupFrame(udid []byte, ids []string, byMember bool, seq uint32) frame {
	return newFrame(412, func(w *writer) {
		w.raw(udid).strs(ids)
		if byMember {
			w.u8(1)
		} else {
			w.u8(0)
		}
		w.u32(seq)
	})
}

func (r *reader) details() map[uint32]string {
	out := map[uint32]string{}
	for range r.count(int64(r.u16()), 6) {
		k := r.u32()
		if v := r.str(); v != "" {
			out[k] = v
		}
	}
	return out
}

func first(all ...string) string {
	for _, s := range all {
		if s != "" {
			return s
		}
	}
	return ""
}

func readLookup(b []byte) (seq uint32, ok bool, people []person, err error) {
	r := &reader{b: b}
	r.skip(20)
	ok = r.u32() == 0
	seq = r.u32()
	for _, p := range list(r, 13, func() person {
		p := person{phone: r.str(), member: r.str()}
		r.str()
		p.photo, p.name = r.str(), r.str()
		d := r.details()
		if r.u8() != 1 {
			return person{}
		}
		p.encrypted, p.name, p.photo = d[2], first(p.name, d[4], d[14]), first(p.photo, d[3], d[15])
		return p
	}) {
		if p.member != "" {
			people = append(people, p)
		}
	}
	return seq, ok, people, r.err
}

// bookEntry: a person as the phone's address book has them.
func (r *reader) bookEntry() person {
	p := person{member: r.str()}
	r.str()
	p.phone, p.name = r.str(), r.str()
	r.str()
	p.photo = r.str()
	r.details()
	r.u32()
	return p
}

type bookUpdate struct {
	token    int64
	revision uint32
	saved    []person
}

func readBookUpdate(b []byte) (*bookUpdate, error) {
	r := &reader{b: b}
	r.skip(20)
	r.u32()
	u := &bookUpdate{revision: r.u32()}
	u.saved = append(list32(r, 18, r.bookEntry), list32(r, 18, r.bookEntry)...)
	list32(r, 2, r.str)
	u.token = r.i64()
	return u, r.err
}

type phoneBook struct {
	saved    []person
	revision int
	last     bool
	seq      uint32
}

func readPhoneBook(b []byte) (*phoneBook, error) {
	r := &reader{b: b}
	r.skip(24)
	p := &phoneBook{saved: list(r, 18, r.bookEntry), revision: r.u16(), last: r.u8() != 0}
	r.skip(1)
	p.seq = r.u32()
	return p, r.err
}

func phoneBookAck(udid []byte, p *phoneBook) frame {
	return newFrame(171, func(w *writer) {
		w.raw(udid).u16(p.revision)
		if p.last {
			w.u8(1)
		} else {
			w.u8(0)
		}
		w.u32(p.seq)
	})
}

// phoneNumber: the server names people it knows nothing of by their number.
var phoneNumber = regexp.MustCompile(`^\s*\+?[0-9]{7,16}\s*$`)

const msgPresence = 159

func presenceFrame(udid []byte, members []string, seq uint32) frame {
	return newFrame(158, func(w *writer) { w.raw(udid).strs(members).u32(seq) })
}

type presence struct {
	member string
	online bool
	last   int64 // ms, 0 = hidden
}

func readPresence(b []byte) (uint32, []presence, error) {
	r := &reader{b: b}
	r.skip(20)
	all := list(r, 11, func() presence { return presence{r.str(), r.u8() != 0, r.ms()} })
	return r.u32(), all, r.err
}

// Groups.

type groupMember struct {
	id    string
	admin bool
	name  string
	photo string
}

func (r *reader) groupMember() groupMember {
	m := groupMember{id: r.str(), name: r.str(), photo: r.str()}
	m.admin = r.u32() == 2
	return m
}

type groupAttributes struct {
	name, icon  string
	community   bool
	nameChanged bool
	iconChanged bool
}

func (r *reader) groupAttributes() *groupAttributes {
	a := &groupAttributes{name: r.str()}
	r.str()
	a.icon = r.str()
	r.str()
	r.str()
	list(r, 2, r.str)
	r.skip(8)
	r.str()
	a.community = r.u32() != 0
	r.u32()
	changed := r.u16()
	a.nameChanged, a.iconChanged = changed&1 != 0, changed&2 != 0
	return a
}

const (
	msgGroupInfo   = 105
	msgGroups      = 450
	msgGroupChange = 114
)

func groupInfoFrame(udid []byte, group int64, seq uint32) frame {
	return newFrame(104, func(w *writer) { w.raw(udid).i64(group).u32(seq) })
}

type groupInfo struct {
	seq       uint32
	id        int64
	status    int // 0 fine, 1 not a member
	name      string
	icon      string
	encrypted bool
	community bool
	members   []groupMember // without this account
	timer     int
}

func readGroupInfo(b []byte) (*groupInfo, error) {
	r := &reader{b: b}
	r.skip(20)
	g := &groupInfo{id: r.i64(), name: r.str()}
	plain := list(r, 6, func() groupMember { return groupMember{id: r.str(), name: r.str(), photo: r.str()} })
	g.status = r.u8()
	g.encrypted = r.u8Or(0)&2 != 0
	g.seq = r.u32Or()
	if r.more() {
		a := r.groupAttributes()
		g.name, g.icon, g.community = first(a.name, g.name), a.icon, a.community
	}
	if r.more() {
		g.members = list(r, 10, r.groupMember)
	}
	if len(g.members) == 0 {
		g.members = plain
	}
	r.u32Or()
	r.u32Or()
	return g, r.err
}

type recoveredGroup struct {
	id        int64
	name      string
	icon      string
	encrypted bool
	members   []groupMember
}

// readGroups: the groups the account was in before this computer was linked.
func readGroups(b []byte) (last bool, people []person, groups []recoveredGroup, err error) {
	r := &reader{b: b}
	r.skip(26)
	last = r.u8() != 0
	people = list(r, 17, func() person {
		r.str()
		p := person{member: r.str()}
		r.str()
		p.phone, p.name, p.photo, p.encrypted = r.str(), r.str(), r.str(), r.str()
		r.u8()
		r.details()
		return p
	})
	members := func() []groupMember {
		return list(r, 3, func() groupMember { return groupMember{id: r.str(), admin: r.u8() == 2} })
	}
	groups = list(r, 16, func() recoveredGroup {
		g := recoveredGroup{id: r.i64(), name: r.str(), members: members(), icon: r.str()}
		r.skip(2)
		return g
	})
	groups = append(groups, list(r, 12, func() recoveredGroup {
		g := recoveredGroup{id: r.i64(), encrypted: true, members: members()}
		r.skip(2)
		return g
	})...)
	return last, people, groups, r.err
}

type groupChange struct {
	group, token int64
	at           int64
	kind         uint32
	forUs        bool // the server has chosen this computer to answer
	actor, name  string
	actorName    string
	attributes   *groupAttributes
	members      []groupMember
	secret       *groupSecret
	newName      *groupName
}

const (
	groupRenamed   = 0
	groupAdded     = 1
	groupLeft      = 2
	groupAttrs     = 3
	groupAdded2    = 4
	groupRole      = 10
	groupRemoved   = 11
	groupKeyNew    = 12
	groupKeyBack   = 13
	groupKeyWanted = 14
)

func readGroupChange(b []byte) (*groupChange, error) {
	r := &reader{b: b}
	r.skip(20)
	g := &groupChange{group: r.i64(), token: r.i64()}
	g.at = acceptedAt(g.token, r.ms())
	flags := r.u32()
	g.forUs = flags&0x8000 != 0
	g.actor, g.kind, g.actorName, g.name = r.str(), r.u32(), r.str(), r.str()
	r.strOr()
	if r.more() {
		g.attributes = r.groupAttributes()
	}
	if r.more() {
		g.members = list(r, 10, r.groupMember)
	}
	r.u32Or()
	r.u8Or(0)
	r.u32Or()
	if r.more() {
		count := r.u32()
		head := readKeyHeader(r)
		secret := sealed{r.bytes32(), r.raw(16)}
		client := r.u32Or()
		if len(secret.text) > 0 {
			g.secret = &groupSecret{client, count, head, secret}
		}
		if r.more() {
			if name := r.bytes32(); len(name) > 0 {
				g.newName = &groupName{client: client, iv: r.u32(), count: r.u32()}
				g.newName.body = sealed{name, r.raw(16)}
			}
		}
	}
	return g, r.err
}

func groupChangeAck(g *groupChange, understood bool) frame {
	n := 0
	if g.kind == groupKeyBack {
		n = 8
	}
	if understood {
		n |= 1
	}
	return newFrame(115, func(w *writer) { w.i64(g.group).i64(g.token).u16(n) })
}

const msgTimer = 480

type timerChange struct {
	member       string
	group, token int64
	kind         int // 1 changed, 2 a screenshot was taken
	seconds      int
}

func readTimer(b []byte) (*timerChange, error) {
	r := reader{b: b}
	t := &timerChange{r.str(), r.i64(), r.i64(), r.u8(), int(r.u32())}
	return t, r.err
}

// communitiesCursor: only the place to go on from is of use here.
func communitiesCursor(b []byte) (int64, error) {
	r := &reader{b: b}
	one := func() bool { r.skip(21); r.str(); r.str(); return true }
	r.skip(20)
	list(r, 25, one)
	if r.more() {
		list(r, 41, func() bool { one(); r.skip(16); return true })
	}
	return r.i64Or(), r.err
}

// The pass for the media server.
const msgPass = 835

func readPass(b []byte) (seq uint32, pass string, end int64, err error) {
	r := reader{b: b}
	ok := r.u8() == 0
	seq, pass, end = r.u32(), r.str(), r.ms()
	if !ok {
		pass = ""
	}
	return seq, pass, end, r.err
}
