// End-to-end encryption: a session with every device of a person, one key
// chain for a group. Everything here is a value that is never changed: what
// moves on comes back as a new one, to be stored before it is used.
// Ported from Nova (MIT, see NOTICE).
package main

import (
	"bytes"
	"errors"
	"fmt"
	"slices"
	"sort"
	"unicode/utf8"
)

// preKey: a pair a peer starts a session with, and the first ratchet pair
// this end uses in it. The server gives each out once.
type preKey struct{ key, ratchet keyPair }

func newPreKey() preKey { return preKey{newPair(), newPair()} }

// keyHeader wraps a message's key for one session.
type keyHeader struct {
	epoch, counter uint32
	ratchet        []byte // the sender's, public
	wrapped        []byte
}

func readKeyHeader(r *reader) keyHeader {
	return keyHeader{r.u32(), r.u32(), r.raw(32), r.raw(16)}
}

type sessionHeader struct {
	id uint32
	keyHeader
}

func (w *writer) headers(all []sessionHeader) *writer {
	all = slices.Clone(all)
	sort.Slice(all, func(i, j int) bool { return all[i].id < all[j].id })
	w.u16(len(all))
	for _, h := range all {
		w.u32(h.id).u32(h.epoch).u32(h.counter).raw(h.ratchet).raw(h.wrapped)
	}
	return w
}

// peerSession: this end of a session with one device of a peer: a double
// ratchet with whole epochs. The side whose turn it is picks a new key, and
// both work out the epoch's secret from it.
type peerSession struct {
	id             uint32
	initiator      bool
	epoch, counter uint32
	root           []byte
	ratchet        keyPair
	secret         []byte
	peerRatchet    []byte
	// for messages the peer sent before it learned of this epoch
	previous []byte
}

func advance(root, shared []byte) (newRoot, secret []byte) {
	chain := mac(root, shared)
	return mac(chain, []byte("root")), mac(chain, []byte("mesg"))
}

// ourTurn: odd epochs belong to the one who began, even ones to the other.
func (s peerSession) ourTurn() bool { return (s.epoch%2 == 1) != s.initiator }

func (s peerSession) direction(secret []byte, sending bool) []byte {
	if sending == s.initiator {
		return mac(secret, []byte("encA"))
	}
	return mac(secret, []byte("encB"))
}

// wrap encrypts a message's key for the other end.
func (s peerSession) wrap(key []byte) (peerSession, sessionHeader, error) {
	if s.ourTurn() {
		fresh := newPair()
		shared, err := fresh.agree(s.peerRatchet)
		if err != nil {
			return s, sessionHeader{}, err
		}
		s.previous = s.secret
		s.root, s.secret = advance(s.root, shared)
		s.epoch, s.counter, s.ratchet = s.epoch+1, 0, fresh
	}
	h := keyHeader{s.epoch, s.counter, s.ratchet.public, salsaXOR(s.direction(s.secret, true), uint64(s.counter), key)}
	s.counter++
	return s, sessionHeader{s.id, h}, nil
}

func (s peerSession) unwrap(h keyHeader) (peerSession, []byte, error) {
	if h.epoch == s.epoch+1 {
		if s.ourTurn() {
			return s, nil, fmt.Errorf("%w: it is not the peer's turn", errDecrypt)
		}
		shared, err := s.ratchet.agree(h.ratchet)
		if err != nil {
			return s, nil, err
		}
		s.previous = s.secret
		s.root, s.secret = advance(s.root, shared)
		s.epoch, s.peerRatchet = s.epoch+1, h.ratchet
	}
	secret := s.secret
	if h.epoch != s.epoch {
		secret = s.previous
		if h.epoch != s.epoch-1 {
			secret = nil
		}
	}
	if secret == nil {
		return s, nil, fmt.Errorf("%w: epoch %d at epoch %d", errDecrypt, h.epoch, s.epoch)
	}
	return s, salsaXOR(s.direction(secret, false), uint64(h.counter), h.wrapped), nil
}

func (s peerSession) encode() []byte {
	first := 0
	if s.initiator {
		first = 1
	}
	return (&writer{}).u32(s.id).u8(first).u32(s.epoch).u32(s.counter).
		raw(s.root).raw(s.ratchet.private).raw(s.secret).raw(s.peerRatchet).raw(s.previous).b
}

func decodeSession(b []byte) (peerSession, error) {
	r := reader{b: b}
	s := peerSession{id: r.u32(), initiator: r.u8() == 1, epoch: r.u32(), counter: r.u32(), root: r.raw(32)}
	ratchet := r.raw(32)
	s.secret, s.peerRatchet = r.raw(32), r.raw(32)
	if r.more() {
		s.previous = r.raw(32)
	}
	if r.err != nil {
		return s, r.err
	}
	var err error
	s.ratchet, err = pairOf(ratchet)
	return s, err
}

// offer: a one-time key of a peer's device, and the id the session begun
// with it will have.
type offer struct {
	id           uint32
	key, ratchet []byte
}

// sessionStart: what the other end works out the same session from.
type sessionStart struct {
	id                         uint32
	preKey, ephemeral, ratchet []byte
}

func initiate(identity keyPair, peerIdentity []byte, o offer) (peerSession, sessionStart, error) {
	eph, ratchet := newPair(), newPair()
	a, e1 := identity.agree(o.key)
	b, e2 := eph.agree(peerIdentity)
	c, e3 := eph.agree(o.key)
	d, e4 := ratchet.agree(o.ratchet)
	if err := errors.Join(e1, e2, e3, e4); err != nil {
		return peerSession{}, sessionStart{}, err
	}
	s := peerSession{id: o.id, initiator: true, epoch: 1, ratchet: ratchet, peerRatchet: o.ratchet}
	s.root, s.secret = advance(hash(a, b, c), d)
	return s, sessionStart{o.id, o.key, eph.public, ratchet.public}, nil
}

// accept takes up a session a peer began with one of this computer's keys.
func accept(identity keyPair, own preKey, peerIdentity []byte, st sessionStart) (peerSession, error) {
	a, e1 := own.key.agree(peerIdentity)
	b, e2 := identity.agree(st.ephemeral)
	c, e3 := own.key.agree(st.ephemeral)
	d, e4 := own.ratchet.agree(st.ratchet)
	if err := errors.Join(e1, e2, e3, e4); err != nil {
		return peerSession{}, err
	}
	s := peerSession{id: st.id, epoch: 1, ratchet: own.ratchet, peerRatchet: st.ratchet}
	s.root, s.secret = advance(hash(a, b, c), d)
	return s, nil
}

// groupKey: the key chain the members of a group share. Every message moves
// it one step on, and who knows a step can work out all later ones. The
// pair names the chain: a new secret comes with a new pair.
type groupKey struct {
	pair keyPair
	// newest first; older ones stay for messages that come late
	steps []groupStep
	// the chain before the last change of the key
	replaced *groupKey
}

type groupStep struct {
	count uint32
	key   []byte
}

func groupKeyOf(count uint32, secret, private []byte) (*groupKey, error) {
	p, err := pairOf(private)
	return &groupKey{pair: p, steps: []groupStep{{count, secret}}}, err
}

func newGroupKey() *groupKey {
	private := random(32)
	private[0] &= 0xf8
	private[31] = private[31]&0x7f | 0x40
	k, err := groupKeyOf(0, random(16), private)
	if err != nil {
		panic(err) // never: 32 bytes are always a key
	}
	return k
}

func (k *groupKey) count() uint32  { return k.steps[0].count }
func (k *groupKey) secret() []byte { return k.steps[0].key }

// at gives the message key at a step, and the chain moved on when it was
// behind.
func (k *groupKey) at(count uint32) (*groupKey, []byte, error) {
	i := slices.IndexFunc(k.steps, func(s groupStep) bool { return s.count <= count })
	if i < 0 || count-k.steps[i].count > 4096 {
		return k, nil, fmt.Errorf("%w: group step %d, here %d", errDecrypt, count, k.count())
	}
	key := k.steps[i].key
	for n := k.steps[i].count; n < count; n++ {
		key = mac(hash(key), []byte("ratc"))[:16]
	}
	if count > k.count() {
		n := *k
		n.steps = k.moved(groupStep{count, key})
		return &n, key, nil
	}
	return k, key, nil
}

// next is the step to send with.
func (k *groupKey) next() (*groupKey, uint32, []byte, error) {
	n, key, err := k.at(k.count() + 1)
	return n, n.count(), key, err
}

// moved keeps the first known step and some of the later ones, so that late
// messages stay cheap to reach.
func (k *groupKey) moved(s groupStep) []groupStep {
	older := k.steps
	if len(older) > 1 && older[0].count-older[1].count < 50 {
		older = older[1:]
	}
	out := append([]groupStep{s}, older...)
	if len(out) > 8 {
		out = append(out[:7:7], out[len(out)-1])
	}
	return out
}

// open reads with this chain, or with the one it replaced.
func (k *groupKey) open(count uint32, read func(key []byte) ([]byte, error)) (*groupKey, []byte, error) {
	n, key, err := k.at(count)
	if err == nil {
		var out []byte
		if out, err = read(key); err == nil {
			return n, out, nil
		}
	}
	if k.replaced != nil {
		if older, key, e := k.replaced.at(count); e == nil {
			if out, e := read(key); e == nil {
				c := *k
				c.replaced = older
				return &c, out, nil
			}
		}
	}
	return k, nil, err
}

// merge takes a secret another member sent. They come late or twice, so
// they never move the chain back.
func (k *groupKey) merge(got *groupKey) *groupKey {
	same := func(a, b *groupKey) bool { return bytes.Equal(a.pair.private, b.pair.private) }
	switch {
	case same(k, got):
		n := *k
		if got.count() > k.count() {
			n.steps = k.moved(got.steps[0])
			return &n
		}
		n.steps = slices.Clone(k.steps)
		for _, s := range got.steps {
			if !slices.ContainsFunc(n.steps, func(x groupStep) bool { return x.count == s.count }) {
				n.steps = append(n.steps, s)
			}
		}
		sort.Slice(n.steps, func(i, j int) bool { return n.steps[i].count > n.steps[j].count })
		return &n
	case k.replaced != nil && same(k.replaced, got):
		return k
	}
	old := *k
	old.replaced = nil
	return &groupKey{got.pair, got.steps, &old}
}

func (k *groupKey) encode() []byte {
	w := &writer{}
	for c := k; c != nil; c = c.replaced {
		w.raw(c.pair.private).u16(len(c.steps))
		for _, s := range c.steps {
			w.u32(s.count).raw(s.key)
		}
	}
	return w.b
}

func decodeGroupKey(b []byte) (*groupKey, error) {
	r := &reader{b: b}
	chain := func() (*groupKey, error) {
		private := r.raw(32)
		steps := list(r, 20, func() groupStep { return groupStep{r.u32(), r.raw(16)} })
		if r.err != nil || len(steps) == 0 {
			return nil, errMalformed
		}
		p, err := pairOf(private)
		return &groupKey{pair: p, steps: steps}, err
	}
	k, err := chain()
	if err == nil && r.more() {
		k.replaced, err = chain()
	}
	return k, err
}

// wire: everything a message carries besides who it is for.
type wire struct {
	media       int
	clientMedia int64
	text        string
	info        string // JSON: what the other fields have no place for
	// an uploaded file: the sender knows its object, others get an id to
	// download it with
	object        int64
	download      string
	bucket        string
	key           *mediaKey
	duration      uint32
	lat, lon      int32
	thumb         []byte
	mediaExtra    string
	messageExtra  string
	extraFlags    int64
	repliedMember string
	mentioned     []string
}

func encodeBody(c *wire, at int64) []byte {
	k := c.key
	if k == nil {
		k = &mediaKey{make([]byte, 16), make([]byte, 16), 0}
	}
	return (&writer{}).str(c.text).i64(at).i32(c.lon).i32(c.lat).u32(c.duration).u32(0).str(c.info).
		raw(k.key).raw(k.digest).u16(int(k.flags)).b
}

// decodeBody fills in the encrypted fields.
func decodeBody(plain []byte, c wire) (*wire, error) {
	r := reader{b: plain}
	c.text = r.str()
	r.i64()
	c.lon, c.lat, c.duration = r.i32(), r.i32(), r.u32()
	r.skip(4)
	c.info = r.str()
	k := &mediaKey{key: r.raw(16), digest: r.raw(16)}
	k.flags = int32(r.u16Or())
	if k.usable() {
		c.key = k
	}
	return &c, r.err
}

// The mark of an encrypted message in its number; answers have it too.
const encryptedSeq = 0x80000000

// sealDirect encrypts a message for all devices of a person and the other
// ones of this account. The sessions given back must be stored before it is
// sent.
func sealDirect(member string, seq uint32, c *wire, at int64, timer int, theirs, own []peerSession) (frame, []peerSession, []peerSession, error) {
	key := random(16)
	body := seal(key, encodeBody(c, at), dataNonce)
	thumb := noPart
	if len(c.thumb) > 0 {
		thumb = seal(key, c.thumb, dataNonce)
	}
	wrapAll := func(all []peerSession) (next []peerSession, out []sessionHeader, err error) {
		for _, s := range all {
			n, h, err := s.wrap(key)
			if err != nil {
				return nil, nil, err
			}
			next, out = append(next, n), append(out, h)
		}
		return next, out, nil
	}
	theirs, theirHeads, err := wrapAll(theirs)
	if err != nil {
		return frame{}, nil, nil, err
	}
	own, ownHeads, err := wrapAll(own)
	if err != nil {
		return frame{}, nil, nil, err
	}
	f := newFrame(302, func(w *writer) {
		w.str(member).u32(seq | encryptedSeq).u8(c.media).i64(c.object).str(c.download).str(c.bucket).u8(0)
		w.headers(theirHeads).headers(ownHeads)
		w.bytes32(body.text).raw(body.tag).bytes(thumb.text).raw(thumb.tag)
		w.u16(1).u16(0).u32(uint32(timer)).i64(c.extraFlags).i64(c.clientMedia)
		w.str(c.mediaExtra).str(c.messageExtra).str("")
	})
	return f, theirs, own, f.check()
}

// Messages from another device of this account have this flag.
const fromOwnDevice = 0x10

type directIn struct {
	token   int64
	member  string // the other person, also for what this account sent elsewhere
	name    string
	session uint32
	flags   uint32
	at      int64
	timer   int
	around  wire
	head    keyHeader
	body    sealed
	thumb   sealed
}

const msgDirect = 306

func readDirect(b []byte) (*directIn, error) {
	r := &reader{b: b}
	r.skip(20)
	m := &directIn{token: r.i64()}
	r.skip(4)
	m.member, m.session, m.flags = r.str(), r.u32(), r.u32()
	m.around = wire{media: r.u8(), download: r.str(), bucket: r.str()}
	m.name = r.str()
	m.at = acceptedAt(m.token, r.ms())
	m.head = readKeyHeader(r)
	m.body = sealed{r.bytes(), r.raw(16)}
	m.thumb = sealed{r.bytes(), r.raw(16)}
	r.u16Or()
	m.timer = int(r.u32Or())
	return m, r.err
}

func (m *directIn) open(s peerSession) (peerSession, *wire, error) {
	s, key, err := s.unwrap(m.head)
	if err != nil {
		return s, nil, err
	}
	plain, err := m.body.open(key, dataNonce)
	if err != nil {
		return s, nil, err
	}
	c, err := decodeBody(plain, m.around)
	if err == nil && len(m.thumb.text) > 0 {
		c.thumb, err = m.thumb.open(key, dataNonce)
	}
	return s, c, err
}

// What is encrypted with a group's key is bound to the sender's connection.
func groupNonce(client, iv uint32) uint64 { return uint64(client)<<32 | uint64(iv) }

func newIV() uint32 { r := reader{b: random(4)}; return r.u32() }

// sealGroup: the key given back must be stored before the message is sent.
func sealGroup(group int64, seq uint32, c *wire, at int64, timer int, client uint32, k *groupKey) (frame, *groupKey, error) {
	iv := newIV()
	k, count, key, err := k.next()
	if err != nil {
		return frame{}, nil, err
	}
	body, thumb := seal(key, encodeBody(c, at), groupNonce(client, iv)), noPart
	if len(c.thumb) > 0 {
		// uses up the next step
		if k, _, key, err = k.next(); err != nil {
			return frame{}, nil, err
		}
		thumb = seal(key, c.thumb, groupNonce(client, iv))
	}
	f := newFrame(311, func(w *writer) {
		w.i64(group).u32(seq | encryptedSeq).u8(c.media).i64(c.object).str(c.download).str(c.bucket).u32(0)
		w.u32(uint32(utf8.RuneCountInString(c.text))).u32(2).u32(uint32(len(c.thumb) + 2))
		w.i64(at).u32(iv).u32(count)
		w.bytes32(body.text).raw(body.tag).bytes(thumb.text).raw(thumb.tag)
		w.u16(0).u32(uint32(timer)).i64(c.extraFlags).i64(c.clientMedia)
		w.str(c.mediaExtra).str(c.repliedMember).strs(c.mentioned).str(c.messageExtra)
	})
	return f, k, f.check()
}

type groupIn struct {
	group, token int64
	sender, name string
	at           int64
	flags        uint32
	timer        int
	client, iv   uint32
	count        uint32
	around       wire
	body, thumb  sealed
}

const msgGroup = 312

func readGroup(b []byte) (*groupIn, error) {
	r := &reader{b: b}
	m := &groupIn{client: r.u32(), sender: r.str()}
	r.skip(4)
	m.token, m.group = r.i64(), r.i64()
	m.at = acceptedAt(m.token, r.ms())
	m.around = wire{media: r.u8(), download: r.str(), bucket: r.str()}
	m.name = r.str()
	r.skip(8)
	m.flags, m.iv, m.count = r.u32(), r.u32(), r.u32()
	m.body = sealed{r.bytes32(), r.raw(16)}
	m.thumb = sealed{r.bytes(), r.raw(16)}
	r.u16Or()
	m.timer = int(r.u32Or())
	return m, r.err
}

func (m *groupIn) open(k *groupKey) (*groupKey, *wire, error) {
	nonce := groupNonce(m.client, m.iv)
	k, plain, err := k.open(m.count, func(key []byte) ([]byte, error) { return m.body.open(key, nonce) })
	if err != nil {
		return k, nil, err
	}
	c, err := decodeBody(plain, m.around)
	if err != nil || len(m.thumb.text) == 0 {
		return k, c, err
	}
	k, c.thumb, err = k.open(m.count+1, func(key []byte) ([]byte, error) { return m.thumb.open(key, nonce) })
	return k, c, err
}

// groupSecret: a group's key and name as one member sends them to another.
type groupSecret struct {
	session uint32 // the sender's, it is encrypted with
	count   uint32
	head    keyHeader
	body    sealed
}

func (g *groupSecret) open(s peerSession) (peerSession, *groupKey, string, error) {
	s, key, err := s.unwrap(g.head)
	if err != nil {
		return s, nil, "", err
	}
	plain, err := g.body.open(key, dataNonce)
	if err != nil {
		return s, nil, "", err
	}
	r := reader{b: plain}
	secret, private, name := r.raw(16), r.raw(32), r.str()
	if r.err != nil {
		return s, nil, "", r.err
	}
	k, err := groupKeyOf(g.count, secret, private)
	return s, k, name, err
}

// sealSecret encrypts a group's key and name for the devices of its members.
func sealSecret(k *groupKey, name string, members map[string][]peerSession) (sealed, map[string][]sessionHeader, map[string][]peerSession, error) {
	key := random(16)
	heads, moved := map[string][]sessionHeader{}, map[string][]peerSession{}
	for m, all := range members {
		for _, s := range all {
			n, h, err := s.wrap(key)
			if err != nil {
				return sealed{}, nil, nil, err
			}
			heads[m], moved[m] = append(heads[m], h), append(moved[m], n)
		}
	}
	plain := (&writer{}).raw(k.secret()).raw(k.pair.private).str(name).b
	return seal(key, plain, dataNonce), heads, moved, nil
}

// restoreFrame gives a group's key again to a member who has lost it.
func restoreFrame(group int64, seq uint32, k *groupKey, s sealed, member string, heads []sessionHeader) frame {
	return newFrame(322, func(w *writer) {
		w.i64(group).u32(seq).u32(k.count()).bytes32(s.text).raw(s.tag)
		w.u16(1).str(member).str(member).u32(0).headers(heads)
		w.u32(1)
	})
}

// groupName: a new name for an encrypted group.
type groupName struct {
	client, iv, count uint32
	body              sealed
}

func (g *groupName) open(k *groupKey) (*groupKey, string, error) {
	k, plain, err := k.open(g.count, func(key []byte) ([]byte, error) { return g.body.open(key, groupNonce(g.client, g.iv)) })
	if err != nil {
		return k, "", err
	}
	r := reader{b: plain}
	return k, r.str(), r.err
}
