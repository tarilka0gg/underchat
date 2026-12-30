// The server's side of the protocol, for the tests: what it says to a
// computer, and what it makes of what the computer says.
package main

// sDirect: an encrypted message as the server hands it on.
func sDirect(token int64, member, name string, session, flags uint32, at int64, timer int, w *wire, h keyHeader, body, thumb sealed) frame {
	return newFrame(306, func(o *writer) {
		o.raw(make([]byte, 20)).i64(token).u32(0).str(member).u32(session).u32(flags).u8(w.media).str(w.download).str(w.bucket).str(name).i64(at)
		o.u32(h.epoch).u32(h.counter).raw(h.ratchet).raw(h.wrapped).bytes(body.text).raw(body.tag).bytes(thumb.text).raw(thumb.tag).u16(0).u32(uint32(timer))
	})
}

func sGroup(client uint32, sender string, token, group, at int64, name string, flags, iv, count uint32, timer int, w *wire, body, thumb sealed) frame {
	return newFrame(312, func(o *writer) {
		o.u32(client).str(sender).u32(0).i64(token).i64(group).i64(at).u8(w.media).str(w.download).str(w.bucket).str(name).raw(make([]byte, 8))
		o.u32(flags).u32(iv).u32(count).bytes32(body.text).raw(body.tag).bytes(thumb.text).raw(thumb.tag).u16(0).u32(uint32(timer))
	})
}

func (w *writer) attributes(a *groupAttributes) *writer {
	changed, community := 0, uint32(0)
	if a.nameChanged {
		changed |= 1
	}
	if a.iconChanged {
		changed |= 2
	}
	if a.community {
		community = 1
	}
	return w.str(a.name).str("").str(a.icon).str("").str("").strs([]string{"tag"}).raw(make([]byte, 8)).str("").u32(community).u32(9).u16(changed)
}

func (w *writer) memberList(all []groupMember) *writer {
	w.u16(len(all))
	for _, m := range all {
		role := uint32(1)
		if m.admin {
			role = 2
		}
		w.str(m.id).str(m.name).str(m.photo).u32(role)
	}
	return w
}

// sChange: a change of a group, with its key for one session when there is
// one, and its new name.
func sChange(g *groupChange) frame {
	return newFrame(114, func(w *writer) {
		flags := uint32(0)
		if g.forUs {
			flags = 0x8000
		}
		w.raw(make([]byte, 20)).i64(g.group).i64(g.token).i64(g.at).u32(flags).str(g.actor).u32(g.kind).str(g.actorName).str(g.name).str("")
		at := g.attributes
		if at == nil {
			at = &groupAttributes{}
		}
		w.attributes(at).memberList(g.members).u32(0).u8(0).u32(0)
		if g.secret == nil && g.newName == nil {
			return
		}
		client, count, h, body := uint32(0), uint32(0), keyHeader{ratchet: make([]byte, 32), wrapped: make([]byte, 16)}, noPart
		if s := g.secret; s != nil {
			client, count, h, body = s.session, s.count, s.head, s.body
		} else {
			client = g.newName.client
		}
		w.u32(count).u32(h.epoch).u32(h.counter).raw(h.ratchet).raw(h.wrapped).bytes32(body.text).raw(body.tag).u32(client)
		if n := g.newName; n != nil {
			w.bytes32(n.body.text).u32(n.iv).u32(n.count).raw(n.body.tag)
		} else {
			w.bytes32(nil)
		}
	})
}

func sGroupInfo(g *groupInfo) frame {
	return newFrame(105, func(w *writer) {
		flags := 0
		if g.encrypted {
			flags = 2
		}
		w.raw(make([]byte, 20)).i64(g.id).str("").u16(0).u8(g.status).u8(flags).u32(g.seq)
		w.attributes(&groupAttributes{name: g.name, icon: g.icon, community: g.community}).memberList(g.members).u32(1).u32(uint32(g.timer))
	})
}

func (w *writer) peopleDetails(d map[uint32]string) *writer {
	w.u16(len(d))
	for _, k := range []uint32{2, 3, 4, 14, 15} {
		if v, ok := d[k]; ok {
			w.u32(k).str(v)
		}
	}
	return w
}

func sLookup(seq uint32, people []person) frame {
	return newFrame(413, func(w *writer) {
		w.raw(make([]byte, 20)).u32(0).u32(seq).u16(len(people))
		for _, p := range people {
			w.str(p.phone).str(p.member).str("").str(p.photo).str(p.name).peopleDetails(map[uint32]string{2: p.encrypted}).u8(1)
		}
	})
}

func (w *writer) entry(p person) *writer {
	return w.str(p.member).str("").str(p.phone).str(p.name).str("").str(p.photo).u16(0).u32(0)
}

func sPhoneBook(p *phoneBook) frame {
	return newFrame(410, func(w *writer) {
		last := 0
		if p.last {
			last = 1
		}
		w.raw(make([]byte, 24)).u16(len(p.saved))
		for _, e := range p.saved {
			w.entry(e)
		}
		w.u16(p.revision).u8(last).u8(0).u32(p.seq)
	})
}

func sBookUpdate(u *bookUpdate) frame {
	return newFrame(423, func(w *writer) {
		w.raw(make([]byte, 20)).u32(1).u32(u.revision).u32(uint32(len(u.saved)))
		for _, e := range u.saved {
			w.entry(e)
		}
		w.u32(0).u32(1).str("+1").i64(u.token)
	})
}

func sGroups(last bool, people []person, plain, encrypted []recoveredGroup) frame {
	return newFrame(450, func(w *writer) {
		end := 0
		if last {
			end = 1
		}
		members := func(all []groupMember) {
			w.u16(len(all))
			for _, m := range all {
				role := 1
				if m.admin {
					role = 2
				}
				w.str(m.id).u8(role)
			}
		}
		w.raw(make([]byte, 26)).u8(end).u16(len(people))
		for _, p := range people {
			w.str("").str(p.member).str("").str(p.phone).str(p.name).str(p.photo).str(p.encrypted).u8(0).u16(0)
		}
		w.u16(len(plain))
		for _, g := range plain {
			w.i64(g.id).str(g.name)
			members(g.members)
			w.str(g.icon).u16(0)
		}
		w.u16(len(encrypted))
		for _, g := range encrypted {
			w.i64(g.id)
			members(g.members)
			w.u16(0)
		}
	})
}

func sPeerKeys(p *peerKeys) frame {
	return newFrame(321, func(w *writer) {
		w.u8(p.status).str(p.member).raw(p.identity).u16(len(p.offers))
		for _, o := range p.offers {
			w.u32(o.id).raw(o.key).raw(o.ratchet)
		}
		w.u16(len(p.removed))
		for _, id := range p.removed {
			w.u32(id)
		}
	})
}

func sSession(token int64, member string, identity []byte, st sessionStart) frame {
	return newFrame(305, func(w *writer) {
		w.i64(token).str(member).u32(st.id).raw(identity).raw(st.preKey).raw(st.ephemeral).raw(st.ratchet)
	})
}

func sSendReply(seq uint32, token int64, status int) frame {
	return newFrame(74, func(w *writer) {
		w.raw(make([]byte, 20)).u32(seq | encryptedSeq).i64(token).u8(status).u32(0).str("").u16(0)
	})
}

func sPlainDirect(token int64, sender, name string, at int64, own bool, c *wire, timer int) frame {
	return newFrame(75, func(w *writer) {
		flags := uint32(0)
		if own {
			flags = 0x10
		}
		w.str(sender).raw(make([]byte, 20)).i64(token).str(c.text).i64(at).u32(flags).u32(0).i32(c.lon).i32(c.lat).u8(c.media)
		w.str(c.bucket).str(c.download).bytes(c.thumb).str(name).i64(0).u32(c.duration).u32(0).str(c.info).u16(0).u32(uint32(timer))
	})
}

func sPlainGroup(group int64, groupName string, token int64, sender, name string, at int64, c *wire, timer int) frame {
	return newFrame(101, func(w *writer) {
		w.raw(make([]byte, 20)).i64(group).str(groupName).i64(token).str(sender).str(c.text).i64(at).u32(0).u32(0).str(name).i64(0)
		w.i32(c.lon).i32(c.lat).u8(c.media).str(c.bucket).str(c.download).bytes(c.thumb).u32(c.duration).u32(0).str(c.info).u32(0).u16(0).u32(uint32(timer))
	})
}

func sReaction(token, group, message int64, member string, code uint32, text string, at int64) frame {
	return newFrame(337, func(w *writer) {
		set := 0
		if code > 0 {
			set = 1
		}
		w.i64(group).i64(token).i64(message).str(member).u32(0).u8(set).i64(at).u32(0).u32(code).u32(1 - min(code, 1)).str(text)
	})
}

// What a computer sends.

func (r *reader) headerList() []sessionHeader {
	return list(r, 60, func() sessionHeader { return sessionHeader{r.u32(), readKeyHeader(r)} })
}

type sentDirect struct {
	member      string
	seq         uint32
	theirs, own []sessionHeader
	body, thumb sealed
	timer       int
	w           wire
}

func readSentDirect(b []byte) (*sentDirect, error) {
	r := &reader{b: b}
	m := &sentDirect{member: r.str(), seq: r.u32() &^ encryptedSeq}
	m.w.media, m.w.object, m.w.download, m.w.bucket = r.u8(), r.i64(), r.str(), r.str()
	r.u8()
	m.theirs, m.own = r.headerList(), r.headerList()
	m.body, m.thumb = sealed{r.bytes32(), r.raw(16)}, sealed{r.bytes(), r.raw(16)}
	r.u16()
	r.u16()
	m.timer, m.w.extraFlags, m.w.clientMedia = int(r.u32()), r.i64(), r.i64()
	m.w.mediaExtra, m.w.messageExtra = r.str(), r.str()
	r.str()
	return m, r.end()
}

// end: nothing may be left over.
func (r *reader) end() error {
	if r.err == nil && len(r.b) > 0 {
		r.fail("something is left over")
	}
	return r.err
}

type sentGroup struct {
	group       int64
	seq, iv     uint32
	count       uint32
	at          int64
	body, thumb sealed
	timer       int
	w           wire
}

func readSentGroup(b []byte) (*sentGroup, error) {
	r := &reader{b: b}
	m := &sentGroup{group: r.i64(), seq: r.u32() &^ encryptedSeq}
	m.w.media, m.w.object, m.w.download, m.w.bucket = r.u8(), r.i64(), r.str(), r.str()
	r.skip(16)
	m.at, m.iv, m.count = r.i64(), r.u32(), r.u32()
	m.body, m.thumb = sealed{r.bytes32(), r.raw(16)}, sealed{r.bytes(), r.raw(16)}
	r.u16()
	m.timer, m.w.extraFlags, m.w.clientMedia = int(r.u32()), r.i64(), r.i64()
	m.w.mediaExtra, m.w.repliedMember = r.str(), r.str()
	m.w.mentioned = list(r, 2, r.str)
	m.w.messageExtra = r.str()
	return m, r.end()
}

func readStarts(b []byte) (member string, seq uint32, identity []byte, starts []sessionStart, err error) {
	r := &reader{b: b}
	member, seq, identity = r.str(), r.u32(), r.raw(32)
	starts = list32(r, 100, func() sessionStart { return sessionStart{r.u32(), r.raw(32), r.raw(32), r.raw(32)} })
	return member, seq, identity, starts, r.end()
}
