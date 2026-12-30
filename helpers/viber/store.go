// What is kept on this computer. Viber keeps no messages on its servers, so
// this is the only place they are read from; the encryption keys lie beside
// them, and both change together or not at all.
package main

import (
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"time"

	_ "modernc.org/sqlite"
)

type store struct{ db *sql.DB }

// tx: one change of the store. Nothing else reads or writes meanwhile, so
// never begin one within another, nor wait for the network in one.
type tx struct{ *sql.Tx }

func openStore(dir string) (*store, error) {
	// it holds the account's keys: nobody else's business, wherever it is
	// copied to (its -wal and -shm get the same mode)
	f, err := os.OpenFile(filepath.Join(dir, "viber.db"), os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, err
	}
	f.Close()
	d, err := sql.Open("sqlite", fmt.Sprintf("file:%s?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)&_txlock=immediate", filepath.Join(dir, "viber.db")))
	if err != nil {
		return nil, err
	}
	d.SetMaxOpenConns(1)
	_, err = d.Exec(`
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS people (member TEXT PRIMARY KEY, encrypted TEXT NOT NULL DEFAULT '', phone TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL DEFAULT '', saved TEXT NOT NULL DEFAULT '', photo TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS people_encrypted ON people (encrypted);
CREATE INDEX IF NOT EXISTS people_phone ON people (phone);
CREATE TABLE IF NOT EXISTS chats (id TEXT PRIMARY KEY, grp INTEGER NOT NULL DEFAULT 0, title TEXT NOT NULL DEFAULT '',
  icon TEXT NOT NULL DEFAULT '', community INTEGER NOT NULL DEFAULT 0, gone INTEGER NOT NULL DEFAULT 0,
  encrypted INTEGER NOT NULL DEFAULT 0, timer INTEGER NOT NULL DEFAULT 0, ts INTEGER NOT NULL DEFAULT 0, read INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS members (chat TEXT NOT NULL, member TEXT NOT NULL, admin INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (chat, member));
CREATE TABLE IF NOT EXISTS msgs (chat TEXT NOT NULL, id TEXT NOT NULL, token INTEGER NOT NULL, sender TEXT NOT NULL, ts INTEGER NOT NULL,
  content TEXT NOT NULL, status TEXT NOT NULL DEFAULT '', edited INTEGER NOT NULL DEFAULT 0, thumb BLOB, path TEXT NOT NULL DEFAULT '',
  timer INTEGER NOT NULL DEFAULT 0, ends INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (chat, id));
CREATE INDEX IF NOT EXISTS msgs_time ON msgs (chat, ts);
CREATE INDEX IF NOT EXISTS msgs_token ON msgs (token);
CREATE INDEX IF NOT EXISTS msgs_ends ON msgs (ends) WHERE ends > 0;
CREATE TABLE IF NOT EXISTS reactions (token INTEGER NOT NULL, member TEXT NOT NULL, emoji TEXT NOT NULL, PRIMARY KEY (token, member));
CREATE TABLE IF NOT EXISTS options (token INTEGER PRIMARY KEY, text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS received (token INTEGER PRIMARY KEY, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (member TEXT NOT NULL, id INTEGER NOT NULL, state BLOB NOT NULL, started INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (member, id));
CREATE TABLE IF NOT EXISTS prekeys (public TEXT PRIMARY KEY, private BLOB NOT NULL, ratchet BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS identities (member TEXT PRIMARY KEY, key BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS groupkeys (grp INTEGER PRIMARY KEY, state BLOB NOT NULL);`)
	if err != nil {
		d.Close()
		return nil, err
	}
	return &store{d}, nil
}

func (s *store) do(change func(t *tx) error) error {
	t, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer t.Rollback()
	if err := change(&tx{t}); err != nil {
		return err
	}
	return t.Commit()
}

// get reads one thing out of the store.
func get[T any](s *store, read func(t *tx) T) (out T) {
	if err := s.do(func(t *tx) error { out = read(t); return nil }); err != nil {
		logf("store: %v", err)
	}
	return out
}

func (t *tx) run(q string, args ...any) error {
	_, err := t.Exec(q, args...)
	return err
}

func rows[T any](t *tx, scan func(*sql.Rows) (T, error), q string, args ...any) (out []T, err error) {
	r, err := t.Query(q, args...)
	if err != nil {
		return nil, err
	}
	defer r.Close()
	for r.Next() {
		v, err := scan(r)
		if err != nil {
			return nil, err
		}
		out = append(out, v)
	}
	return out, r.Err()
}

func (t *tx) meta(key string) (out string) {
	_ = t.QueryRow(`SELECT value FROM meta WHERE key = ?`, key).Scan(&out)
	return out
}

func (t *tx) setMeta(key, value string) error {
	return t.run(`INSERT INTO meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value`, key, value)
}

func (t *tx) counter(key string) (n int64) {
	_, _ = fmt.Sscan(t.meta(key), &n)
	return n
}

func (t *tx) setCounter(key string, n int64) error { return t.setMeta(key, fmt.Sprint(n)) }

// isNew remembers that a message was taken in; the server says each until it
// hears that.
func (t *tx) isNew(token int64) (bool, error) {
	r, err := t.Exec(`INSERT OR IGNORE INTO received (token, at) VALUES (?, ?)`, token, time.Now().UnixMilli())
	if err != nil {
		return false, err
	}
	n, err := r.RowsAffected()
	return n > 0, err
}

// People.

type contact struct {
	person
	saved string // as the phone's address book has them
}

func (t *tx) contact(member string) (c contact, ok bool) {
	c.member = member
	err := t.QueryRow(`SELECT encrypted, phone, name, saved, photo FROM people WHERE member = ?`, member).
		Scan(&c.encrypted, &c.phone, &c.name, &c.saved, &c.photo)
	return c, err == nil
}

func (t *tx) putContact(c contact) error {
	return t.run(`INSERT OR REPLACE INTO people (member, encrypted, phone, name, saved, photo) VALUES (?,?,?,?,?,?)`,
		c.member, c.encrypted, c.phone, c.name, c.saved, c.photo)
}

// resolve: the member behind any of the ids the server has for a person.
func (t *tx) resolve(id string) string {
	if id == "" {
		return id
	}
	var out string
	if t.QueryRow(`SELECT member FROM people WHERE member = ?1 OR encrypted = ?1 OR phone = ?1 ORDER BY member != ?1 LIMIT 1`, id).Scan(&out) == nil {
		return out
	}
	return id
}

func (t *tx) contacts() ([]contact, error) {
	return rows(t, func(r *sql.Rows) (c contact, err error) {
		return c, r.Scan(&c.member, &c.encrypted, &c.phone, &c.name, &c.saved, &c.photo)
	}, `SELECT member, encrypted, phone, name, saved, photo FROM people`)
}

// Chats: a person's member id, or "g" and a group's number.

type chat struct {
	id        string
	group     int64
	title     string
	icon      string
	community bool
	gone      bool // this account has left
	encrypted bool
	timer     int
	ts        int64
	read      int64
}

func groupID(n int64) string { return fmt.Sprintf("g%d", n) }

const chatCols = `id, grp, title, icon, community, gone, encrypted, timer, ts, read`

func scanChat(r interface{ Scan(...any) error }) (c chat, err error) {
	return c, r.Scan(&c.id, &c.group, &c.title, &c.icon, &c.community, &c.gone, &c.encrypted, &c.timer, &c.ts, &c.read)
}

func (t *tx) chat(id string) (chat, bool) {
	c, err := scanChat(t.QueryRow(`SELECT `+chatCols+` FROM chats WHERE id = ?`, id))
	return c, err == nil
}

// direct and grouped give the chat with a person and that of a group, made
// when there is none.
func (t *tx) direct(member string) chat {
	c, ok := t.chat(member)
	if !ok {
		c = chat{id: member}
	}
	return c
}

func (t *tx) grouped(n int64) chat {
	c, ok := t.chat(groupID(n))
	if !ok {
		c = chat{id: groupID(n), group: n}
	}
	return c
}

func (t *tx) putChat(c chat) error {
	return t.run(`INSERT OR REPLACE INTO chats (`+chatCols+`) VALUES (?,?,?,?,?,?,?,?,?,?)`,
		c.id, c.group, c.title, c.icon, c.community, c.gone, c.encrypted, c.timer, c.ts, c.read)
}

func (t *tx) chats() ([]chat, error) {
	return rows(t, func(r *sql.Rows) (chat, error) { return scanChat(r) }, `SELECT `+chatCols+` FROM chats`)
}

func (t *tx) unread(c chat) (n int) {
	_ = t.QueryRow(`SELECT count(*) FROM msgs WHERE chat = ? AND sender != '' AND token > ? AND content NOT LIKE '{"kind":"event"%'`, c.id, c.read).Scan(&n)
	return n
}

func (t *tx) members(chat string) ([]groupMember, error) {
	return rows(t, func(r *sql.Rows) (m groupMember, err error) { return m, r.Scan(&m.id, &m.admin) },
		`SELECT member, admin FROM members WHERE chat = ?`, chat)
}

func (t *tx) putMembers(chat string, all []groupMember) error {
	for _, m := range all {
		if err := t.run(`INSERT OR REPLACE INTO members (chat, member, admin) VALUES (?,?,?)`, chat, t.resolve(m.id), m.admin); err != nil {
			return err
		}
	}
	return nil
}

// Messages.

type message struct {
	chat, id string
	token    int64  // 0 until the server has it
	sender   string // "" = this account
	ts       int64  // ms
	c        content
	status   string // of ours: sending, sent, delivered, read, failed
	edited   bool
	thumb    []byte
	path     string // a file of this computer
	timer    int    // seconds from reading it to its end
	ends     int64
}

const msgCols = `chat, id, token, sender, ts, content, status, edited, thumb, path, timer, ends`

func scanMsg(r interface{ Scan(...any) error }) (m message, err error) {
	var raw string
	if err = r.Scan(&m.chat, &m.id, &m.token, &m.sender, &m.ts, &raw, &m.status, &m.edited, &m.thumb, &m.path, &m.timer, &m.ends); err != nil {
		return m, err
	}
	return m, json.Unmarshal([]byte(raw), &m.c)
}

func scanMsgs(r *sql.Rows) (message, error) { return scanMsg(r) }

func (t *tx) putMsg(m message) error {
	return t.run(`INSERT OR REPLACE INTO msgs (`+msgCols+`) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)`,
		m.chat, m.id, m.token, m.sender, m.ts, toJSON(m.c), m.status, m.edited, m.thumb, m.path, m.timer, m.ends)
}

func (t *tx) msg(chat, id string) (message, bool) {
	m, err := scanMsg(t.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE chat = ? AND id = ?`, chat, id))
	return m, err == nil
}

func (t *tx) byToken(token int64) (message, bool) {
	m, err := scanMsg(t.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE token = ? AND token != 0`, token))
	return m, err == nil
}

func (t *tx) deleteMsg(m message) error {
	if err := t.run(`DELETE FROM msgs WHERE chat = ? AND id = ?`, m.chat, m.id); err != nil {
		return err
	}
	return t.run(`DELETE FROM reactions WHERE token = ? AND token != 0`, m.token)
}

// The order of messages: by second, as the window has it, then as the server
// took them; what it has not taken yet comes last.
const (
	oldFirst = ` ORDER BY ts / 1000, token = 0, token, rowid`
	newFirst = ` ORDER BY ts / 1000 DESC, token = 0 DESC, token DESC, rowid DESC`
	place    = `(ts / 1000, token = 0, token, rowid)`
)

// history: up to limit messages before one ("" = the newest), oldest first.
func (t *tx) history(chat, before string, limit int) ([]message, error) {
	q, args := `SELECT `+msgCols+` FROM msgs WHERE chat = ?`, []any{chat}
	if before != "" {
		if _, ok := t.msg(chat, before); !ok {
			return nil, nil
		}
		q += ` AND ` + place + ` < (SELECT ts / 1000, token = 0, token, rowid FROM msgs WHERE chat = ? AND id = ?)`
		args = append(args, chat, before)
	}
	out, err := rows(t, scanMsgs, q+newFirst+` LIMIT ?`, append(args, limit)...)
	slices.Reverse(out)
	return out, err
}

func (t *tx) after(chat, id string, limit int) ([]message, error) {
	return rows(t, scanMsgs, `SELECT `+msgCols+` FROM msgs WHERE chat = ? AND `+place+
		` > (SELECT ts / 1000, token = 0, token, rowid FROM msgs WHERE chat = ? AND id = ?)`+oldFirst+` LIMIT ?`, chat, chat, id, limit)
}

// search goes through the messages, newest first, of one chat or ("") all.
func (t *tx) search(chat string, limit int, match func(message) bool) (out []message, err error) {
	r, err := t.Query(`SELECT `+msgCols+` FROM msgs WHERE ?1 = '' OR chat = ?1 ORDER BY ts DESC`, chat)
	if err != nil {
		return nil, err
	}
	defer r.Close()
	for len(out) < limit && r.Next() {
		if m, err := scanMsg(r); err == nil && match(m) {
			out = append(out, m)
		}
	}
	return out, r.Err()
}

var statusRank = map[string]int{"failed": 0, "sending": 0, "sent": 1, "delivered": 2, "read": 3}

// advance moves ours on to delivered or read: one, or all up to a token.
// Never back.
func (t *tx) advance(chat string, upTo int64, one bool, status string) (ids []string, err error) {
	cmp := `<=`
	if one {
		cmp = `=`
	}
	all, err := rows(t, func(r *sql.Rows) (m message, err error) { return m, r.Scan(&m.id, &m.status) },
		`SELECT id, status FROM msgs WHERE chat = ? AND sender = '' AND token != 0 AND token `+cmp+` ? AND status IN ('sent', 'delivered')`, chat, upTo)
	if err != nil {
		return nil, err
	}
	for _, m := range all {
		if statusRank[m.status] >= statusRank[status] {
			continue
		}
		if err := t.run(`UPDATE msgs SET status = ? WHERE chat = ? AND id = ?`, status, chat, m.id); err != nil {
			return nil, err
		}
		ids = append(ids, m.id)
	}
	return ids, nil
}

func (t *tx) react(token int64, member, emoji string) error {
	if emoji == "" {
		return t.run(`DELETE FROM reactions WHERE token = ? AND member = ?`, token, member)
	}
	return t.run(`INSERT OR REPLACE INTO reactions (token, member, emoji) VALUES (?,?,?)`, token, member, emoji)
}

type reaction struct{ member, emoji string }

func (t *tx) reactions(token int64) []reaction {
	if token == 0 {
		return nil
	}
	out, err := rows(t, func(r *sql.Rows) (x reaction, err error) { return x, r.Scan(&x.member, &x.emoji) },
		`SELECT member, emoji FROM reactions WHERE token = ? ORDER BY rowid`, token)
	if err != nil {
		logf("store: %v", err)
	}
	return out
}

// Keys.

func (t *tx) sessions(member string) ([]peerSession, error) {
	return rows(t, func(r *sql.Rows) (peerSession, error) {
		var b []byte
		if err := r.Scan(&b); err != nil {
			return peerSession{}, err
		}
		return decodeSession(b)
	}, `SELECT state FROM sessions WHERE member = ?`, member)
}

func (t *tx) session(member string, id uint32) (peerSession, bool) {
	var b []byte
	if t.QueryRow(`SELECT state FROM sessions WHERE member = ? AND id = ?`, member, id).Scan(&b) != nil {
		return peerSession{}, false
	}
	s, err := decodeSession(b)
	return s, err == nil
}

func (t *tx) putSession(member string, s peerSession, started int64) error {
	return t.run(`INSERT OR REPLACE INTO sessions (member, id, state, started) VALUES (?,?,?,?)`, member, s.id, s.encode(), started)
}

// moveSessions stores sessions that have moved on, in the change that uses
// what came of it.
func (t *tx) moveSessions(member string, all ...peerSession) error {
	for _, s := range all {
		if err := t.run(`UPDATE sessions SET state = ? WHERE member = ? AND id = ?`, s.encode(), member, s.id); err != nil {
			return err
		}
	}
	return nil
}

func (t *tx) putPreKeys(all []preKey) error {
	for _, k := range all {
		if err := t.run(`INSERT OR REPLACE INTO prekeys (public, private, ratchet) VALUES (?,?,?)`,
			hex.EncodeToString(k.key.public), k.key.private, k.ratchet.private); err != nil {
			return err
		}
	}
	return nil
}

func (t *tx) takePreKey(public []byte) (k preKey, ok bool) {
	var a, b []byte
	if t.QueryRow(`DELETE FROM prekeys WHERE public = ? RETURNING private, ratchet`, hex.EncodeToString(public)).Scan(&a, &b) != nil {
		return k, false
	}
	var e1, e2 error
	k.key, e1 = pairOf(a)
	k.ratchet, e2 = pairOf(b)
	return k, errors.Join(e1, e2) == nil
}

func (t *tx) groupKey(group int64) *groupKey {
	var b []byte
	if t.QueryRow(`SELECT state FROM groupkeys WHERE grp = ?`, group).Scan(&b) != nil {
		return nil
	}
	k, err := decodeGroupKey(b)
	if err != nil {
		return nil
	}
	return k
}

func (t *tx) putGroupKey(group int64, k *groupKey) error {
	return t.run(`INSERT OR REPLACE INTO groupkeys (grp, state) VALUES (?,?)`, group, k.encode())
}

// addGroupKey keeps what is known of the key before.
func (t *tx) addGroupKey(group int64, k *groupKey) error {
	if known := t.groupKey(group); known != nil {
		k = known.merge(k)
	}
	return t.putGroupKey(group, k)
}
