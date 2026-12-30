// One encrypted connection to Viber, and the login that opens it. This
// helper is a computer linked to the phone, as Viber for Linux is.
// Ported from Nova (MIT, see NOTICE).
package main

import (
	"bufio"
	"context"
	"crypto/aes"
	"crypto/hmac"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"strings"
	"sync"
	"time"
)

const (
	appVersion = "27.3.0"
	// what the media server takes from a phone (Android)
	phoneVersion = "28.1.1.0"
	features     = 0x00330492 // protocol version 0x33, linked, and what this can't do
	osVersion    = "Linux 6.12.0 x86_64"
)

var (
	versionBytes = (&writer{}).u16(0x33).u16(4).u16(0x5aaa).u8(1).b
	capabilities = strings.Fields("AD AG AL AR BD BL BV BzMC BzMS BzS1 BzSM CC CH CM CN CoCT CoMR CoNI CoNL CoTN CoTU " +
		"D2 D3 D4 DA DI DL EM GF HT IH L1 M2 MM MN O1 ON P7 P8 PY RC RT SA SB SMA SN SSC TC")
	// what every copy of the app proves itself with
	appSecret = []byte{
		0x94, 0xfe, 0x84, 0xd2, 0xc9, 0x76, 0xe1, 0x2c, 0x5b, 0x40, 0xc8, 0xed, 0x8e, 0x0d, 0x33, 0x89,
		0x12, 0x6c, 0x6f, 0x15, 0x83, 0xab, 0x90, 0x44, 0xf2, 0x86, 0x02, 0xc1, 0xe6, 0x64, 0x64, 0xe9,
	}
	servers = []string{"52.0.252.2:5242", "52.0.252.3:5242", "aloha.viber.com:5242"}
)

// credentials: what the server knows this computer by.
type credentials struct {
	udid, key []byte
	member    string
}

// unlinked: for a computer that waits to be linked; the server expects this
// key from it.
func unlinked(udid []byte) credentials {
	key := make([]byte, 32)
	for i := range key {
		key[i] = 0x55
	}
	return credentials{udid, key, "unlinked"}
}

// profile: how this computer introduces itself, with the public halves of
// its keys.
type profile struct {
	model                             string
	identity, fallback, fallbackRatch []byte
}

func newProfile(name string, identity []byte, fallback preKey) profile {
	return profile{name + " Linux (x86_64)", identity, fallback.key.public, fallback.ratchet.public}
}

type refused struct{ code int }

func (e *refused) Error() string {
	why := map[int]string{1: "too many clients", 2: "the server is busy", 3: "this computer is not linked any more",
		4: "Viber wants a newer version", 5: "Viber refuses the login"}[e.code]
	if why == "" {
		why = fmt.Sprintf("login refused (%d)", e.code)
	}
	return why
}

// signedOut: the phone has unlinked this computer; trying again can't help.
func signedOut(err error) bool {
	var e *refused
	return errors.As(err, &e) && e.code == 3
}

type redirected struct{ to string }

func (e *redirected) Error() string { return "redirected to " + e.to }

type channelKeys struct{ send, recv, sendMAC, recvMAC, proof []byte }

func channelKeysOf(c credentials, nonce []byte) channelKeys {
	secret := mac(appSecret, c.udid, c.key)
	master := mac(secret, nonce)
	label := func(n uint32) []byte { return binary.LittleEndian.AppendUint32(nil, n) }
	return channelKeys{
		send: mac(master, label(42)), recv: mac(master, label(43)),
		sendMAC: mac(master, label(44)), recvMAC: mac(master, label(45)),
		proof: mac(mac(secret, label(46)), c.udid, versionBytes, nonce),
	}
}

// records: `u16 length | u32 number | stream(HMAC | payload)`. The numbers
// only grow, so nothing can be played again.
type records struct {
	keys       channelKeys
	sent, recv uint32
}

const recordExtra = 6 + 32

func recordXOR(key []byte, n uint32, in []byte) []byte {
	c, err := aes.NewCipher(key)
	if err != nil {
		panic(err) // never: the keys are 32 bytes
	}
	out := make([]byte, len(in))
	var block, stream [16]byte
	binary.LittleEndian.PutUint32(block[:], n)
	for i := 0; i < len(in); i += 16 {
		binary.LittleEndian.PutUint32(block[4:], uint32(i/16+1))
		c.Encrypt(stream[:], block[:])
		for j := i; j < min(i+16, len(in)); j++ {
			out[j] = in[j] ^ stream[j-i]
		}
	}
	return out
}

func (c *records) seal(payload []byte) []byte {
	c.sent++
	head := (&writer{}).u16(len(payload) + recordExtra).u32(c.sent).b
	in := append(mac(c.keys.sendMAC, head, payload), payload...)
	return append(head, recordXOR(c.keys.send, c.sent, in)...)
}

func (c *records) open(record []byte) ([]byte, error) {
	if len(record) < recordExtra {
		return nil, fmt.Errorf("%w: a record of %d bytes", errMalformed, len(record))
	}
	n := binary.LittleEndian.Uint32(record[2:])
	if n <= c.recv {
		return nil, fmt.Errorf("%w: record %d after %d", errMalformed, n, c.recv)
	}
	plain := recordXOR(c.keys.recv, n, record[6:])
	if !hmac.Equal(mac(c.keys.recvMAC, record[:6], plain[32:]), plain[:32]) {
		return nil, fmt.Errorf("%w: a record failed its check", errMalformed)
	}
	c.recv = n
	return plain[32:], nil
}

// Around every message: both sides write the first two fields, in opposite
// order.
func sealEnvelope(f frame, client, counter uint32) []byte {
	return (&writer{}).u32(client).u32(0x8003fffc).u16(f.kind).u32(counter).u32(0).raw(f.body).b
}

func openEnvelope(payload []byte) (client uint32, f frame, err error) {
	r := reader{b: payload}
	if r.u32()>>16 != 0x8003 {
		return 0, f, fmt.Errorf("%w: unknown envelope", errMalformed)
	}
	client = r.u32()
	f.kind = r.u16() & 0x7fff
	r.skip(8)
	f.body = r.b
	return client, f, r.err
}

const (
	msgChallenge  = 0x5a
	msgAccepted   = 0x5c
	msgLoginReply = 2
	msgRedirect   = 10
	msgAlive      = 7
)

func helloFrame(c credentials, bookRevision int) frame {
	return newFrame(0x59, func(w *writer) {
		w.u32(0).raw(c.udid).u8(3).u32(0).raw(make([]byte, 32)).u16(0x33).i64(0)
		w.u16(bookRevision).u8(3).u16(0).i64(time.Now().UnixMilli())
	})
}

// answerFrame: counter must be higher than in every login before.
func answerFrame(c credentials, p profile, proof []byte, counter int64, bookRevision int) frame {
	return newFrame(0x5b, func(w *writer) {
		w.raw(c.udid).raw(versionBytes).raw(proof).u8(3).u8(1)
		w.str("eth0").str("").str(appVersion).u16(0).u8(0).str("")
		w.str(p.model).str("Linux").str(osVersion)
		w.u32(0).i64(0).u32(features).u16(0).u8(0).str("")
		w.u16(bookRevision).u16(0).str("").raw(p.identity).u32(0)
		w.raw(p.fallback).raw(p.fallbackRatch).strs(capabilities)
		w.i64(counter).str("").str("")
	})
}

// aliveFrame keeps the connection open. mode 0 makes the account "online"
// for others, 1 is an app in the background, 3 one that is not linked yet.
func aliveFrame(flags int, cursor int64, mode int) frame {
	return newFrame(6, func(w *writer) {
		w.u8(flags).u8(0).i64(time.Now().UnixMilli()).i64(cursor).u8(mode).u16(0).raw(make([]byte, 24))
	})
}

type conn struct {
	net    net.Conn
	in     *bufio.Reader
	client uint32 // also half of the nonce of group messages
	alive  time.Duration
	first  []frame // what this end has to say right after the login

	mu      sync.Mutex
	rec     *records
	counter uint32
}

func (c *conn) send(f frame) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(f.body) > 0x8000 {
		return errors.New("too long for one Viber message")
	}
	c.counter++
	_ = c.net.SetWriteDeadline(time.Now().Add(30 * time.Second))
	_, err := c.net.Write(c.rec.seal(sealEnvelope(f, c.client, c.counter)))
	return err
}

// next waits for the next message.
func (c *conn) next() (frame, error) {
	b, err := readRecord(c.in)
	if err != nil {
		return frame{}, err
	}
	p, err := c.rec.open(b)
	if err != nil {
		return frame{}, err
	}
	client, f, err := openEnvelope(p)
	if err == nil && client != c.client {
		err = fmt.Errorf("%w: a message for another connection", errMalformed)
	}
	return f, err
}

func readRecord(in io.Reader) ([]byte, error) {
	var head [2]byte
	if _, err := io.ReadFull(in, head[:]); err != nil {
		return nil, err
	}
	n := int(binary.LittleEndian.Uint16(head[:]))
	if n < 2 {
		return nil, fmt.Errorf("%w: a record of %d bytes", errMalformed, n)
	}
	b := make([]byte, n)
	copy(b, head[:])
	_, err := io.ReadFull(in, b[2:])
	return b, err
}

// dial logs in, at another server when this one says so.
func dial(ctx context.Context, server string, c credentials, p profile, counter int64, bookRevision int) (*conn, error) {
	for range 3 {
		out, err := dialOne(ctx, server, c, p, counter, bookRevision)
		var to *redirected
		if !errors.As(err, &to) {
			return out, err
		}
		server = to.to
	}
	return nil, errors.New("sent from server to server too many times")
}

func dialOne(ctx context.Context, server string, c credentials, p profile, counter int64, bookRevision int) (*conn, error) {
	d := net.Dialer{Timeout: 8 * time.Second}
	n, err := d.DialContext(ctx, "tcp", server)
	if err != nil {
		return nil, err
	}
	stop := context.AfterFunc(ctx, func() { n.Close() })
	defer stop()
	_ = n.SetDeadline(time.Now().Add(10 * time.Second))
	out, err := logIn(n, c, p, counter, bookRevision)
	if err != nil {
		n.Close()
		return nil, err
	}
	_ = n.SetDeadline(time.Time{})
	return out, nil
}

func logIn(n net.Conn, c credentials, p profile, counter int64, bookRevision int) (*conn, error) {
	in := bufio.NewReader(n)
	say := func(f frame, count uint32) error {
		b := sealEnvelope(f, 0, count)
		_, err := n.Write(append(binary.LittleEndian.AppendUint16(nil, uint16(len(b)+2)), b...))
		return err
	}
	if err := say(helloFrame(c, bookRevision), 0); err != nil {
		return nil, err
	}
	challenge, err := loginStep(in, msgChallenge)
	if err != nil {
		return nil, err
	}
	r := reader{b: challenge}
	r.skip(4)
	nonce := r.raw(32)
	if r.err != nil {
		return nil, r.err
	}
	keys := channelKeysOf(c, nonce)
	if err := say(answerFrame(c, p, keys.proof, counter, bookRevision), 1); err != nil {
		return nil, err
	}
	if _, err := loginStep(in, msgAccepted); err != nil {
		return nil, err
	}
	rec := &records{keys: keys}
	b, err := readRecord(in)
	if err != nil {
		return nil, err
	}
	payload, err := rec.open(b)
	if err != nil {
		return nil, err
	}
	client, f, err := openEnvelope(payload)
	if err != nil {
		return nil, err
	}
	if f.kind != msgLoginReply {
		return nil, fmt.Errorf("%w: %v in place of the login's answer", errMalformed, f)
	}
	r = reader{b: f.body}
	id, alive, status := r.u32(), r.u16(), r.u16()
	if r.err != nil {
		return nil, r.err
	}
	if status != 0 {
		return nil, &refused{status}
	}
	if id == 0 || id != client {
		return nil, fmt.Errorf("%w: whose connection is it", errMalformed)
	}
	out := &conn{net: n, in: in, client: id, alive: time.Duration(alive) * time.Second, rec: rec, counter: 1}
	// a new computer: the server wants its public key. (One that is being
	// linked has none before the phone has sent it.)
	r.u16()
	r.bytes()
	r.u8()
	r.u8()
	for range 9 {
		r.bytes()
	}
	r.u16()
	if flags := r.u32(); r.err == nil && flags&0x100 != 0 && !allZero(p.identity) {
		out.first = append(out.first, frame{308, p.identity})
	}
	for _, f := range out.first {
		if err := out.send(f); err != nil {
			return nil, err
		}
	}
	return out, nil
}

func allZero(b []byte) bool {
	for _, x := range b {
		if x != 0 {
			return false
		}
	}
	return true
}

// loginStep reads the next step of the login; a refusal or another server's
// address may come in its place, not encrypted either.
func loginStep(in io.Reader, kind int) ([]byte, error) {
	b, err := readRecord(in)
	if err != nil {
		return nil, err
	}
	_, f, err := openEnvelope(b[2:])
	if err != nil {
		return nil, err
	}
	r := reader{b: f.body}
	switch f.kind {
	case kind:
		return f.body, nil
	case msgLoginReply:
		r.skip(6)
		return nil, &refused{r.u16()}
	case msgRedirect:
		to := list(&r, 6, func() string {
			a := r.raw(4)
			return net.JoinHostPort(net.IPv4(a[3], a[2], a[1], a[0]).String(), fmt.Sprint(r.u16()))
		})
		if len(to) == 0 {
			return nil, fmt.Errorf("%w: sent to no server", errMalformed)
		}
		return nil, &redirected{to[0]}
	}
	return nil, fmt.Errorf("%w: %v in the login", errMalformed, f)
}
