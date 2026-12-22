// The helper's own store: WhatsApp has no "give me older messages" call, so
// chats, messages (their protobuf, as received) and reactions are kept here,
// in chat.db next to whatsmeow's wa.db.
package main

import (
	"database/sql"
	"fmt"
	"path/filepath"
	"slices"
	"sort"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"google.golang.org/protobuf/proto"
)

type db struct{ *sql.DB }

func openDB(dir string) (*db, error) {
	dsn := fmt.Sprintf("file:%s?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)", filepath.Join(dir, "chat.db"))
	d, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	_, err = d.Exec(`
CREATE TABLE IF NOT EXISTS chats (jid TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', ts INTEGER NOT NULL DEFAULT 0,
  unread INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS msgs (chat TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL, from_me INTEGER NOT NULL,
  ts INTEGER NOT NULL, push TEXT NOT NULL DEFAULT '', raw BLOB, edited INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (chat, id));
CREATE INDEX IF NOT EXISTS msgs_time ON msgs (chat, ts);
CREATE TABLE IF NOT EXISTS reactions (chat TEXT NOT NULL, msg TEXT NOT NULL, sender TEXT NOT NULL, emoji TEXT NOT NULL,
  PRIMARY KEY (chat, msg, sender));
CREATE TABLE IF NOT EXISTS names (jid TEXT PRIMARY KEY, name TEXT NOT NULL);`)
	if err != nil {
		d.Close()
		return nil, err
	}
	// added later: our messages' delivery (sent / delivered / read); an
	// error here only means the column is there already
	_, _ = d.Exec(`ALTER TABLE msgs ADD COLUMN status TEXT NOT NULL DEFAULT ''`)
	return &db{d}, nil
}

// setStatus moves our message on (sent → delivered → read), never back.
func (d *db) setStatus(chat, id, status string) bool {
	rank := map[string]int{"": 0, "sent": 1, "delivered": 2, "read": 3}
	var have string
	if d.QueryRow(`SELECT status FROM msgs WHERE chat = ? AND id = ? AND from_me = 1`, chat, id).Scan(&have) != nil {
		return false
	}
	if rank[status] <= rank[have] {
		return false
	}
	_, err := d.Exec(`UPDATE msgs SET status = ? WHERE chat = ? AND id = ?`, status, chat, id)
	return err == nil
}

type msgRow struct {
	chat, id, sender string
	fromMe           bool
	ts               int64
	push             string
	msg              *waE2E.Message
	edited           bool
	status           string
}

func (d *db) putMsg(r msgRow) error {
	raw, err := proto.Marshal(r.msg)
	if err != nil {
		return err
	}
	_, err = d.Exec(`INSERT INTO msgs (chat, id, sender, from_me, ts, push, raw, edited) VALUES (?,?,?,?,?,?,?,?)
ON CONFLICT (chat, id) DO UPDATE SET raw = excluded.raw, edited = excluded.edited OR msgs.edited,
  push = CASE WHEN excluded.push != '' THEN excluded.push ELSE msgs.push END`,
		r.chat, r.id, r.sender, r.fromMe, r.ts, r.push, raw, r.edited)
	return err
}

func scanMsg(sc interface{ Scan(...any) error }) (msgRow, error) {
	var r msgRow
	var raw []byte
	if err := sc.Scan(&r.chat, &r.id, &r.sender, &r.fromMe, &r.ts, &r.push, &raw, &r.edited, &r.status); err != nil {
		return r, err
	}
	r.msg = &waE2E.Message{}
	_ = proto.Unmarshal(raw, r.msg)
	return r, nil
}

const msgCols = `chat, id, sender, from_me, ts, push, raw, edited, status`

func (d *db) getMsg(chat, id string) (msgRow, bool) {
	r, err := scanMsg(d.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE chat = ? AND id = ?`, chat, id))
	return r, err == nil
}

// Up to `limit` messages older than message `before` ("" = the newest),
// oldest first. Those of one second (WhatsApp counts no finer) stay in the
// order they came in: their row numbers.
func (d *db) history(chat, before string, limit int) []msgRow {
	q := `SELECT ` + msgCols + ` FROM msgs WHERE chat = ? ORDER BY ts DESC, rowid DESC LIMIT ?`
	args := []any{chat, limit}
	if before != "" {
		if b, ok := d.getMsg(chat, before); ok {
			q = `SELECT ` + msgCols + ` FROM msgs WHERE chat = ? AND (ts < ? OR (ts = ? AND rowid < (SELECT rowid FROM msgs WHERE chat = ? AND id = ?))) ORDER BY ts DESC, rowid DESC LIMIT ?`
			args = []any{chat, b.ts, b.ts, chat, b.id, limit}
		}
	}
	rows, err := d.Query(q, args...)
	if err != nil {
		return nil
	}
	defer rows.Close()
	var out []msgRow
	for rows.Next() {
		if r, err := scanMsg(rows); err == nil {
			out = append(out, r)
		}
	}
	slices.Reverse(out)
	return out
}

// search: up to `limit` messages that `match`, the newest first, in one chat
// or ("") all.
func (d *db) search(chat string, limit int, match func(msgRow) bool) ([]msgRow, error) {
	rows, err := d.Query(`SELECT `+msgCols+` FROM msgs WHERE ?1 = '' OR chat = ?1 ORDER BY ts DESC, rowid DESC`, chat)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []msgRow
	for len(out) < limit && rows.Next() {
		if r, err := scanMsg(rows); err == nil && match(r) {
			out = append(out, r)
		}
	}
	return out, rows.Err()
}

// Up to `limit` messages newer than message `after`, oldest first.
func (d *db) newer(chat, after string, limit int) []msgRow {
	b, ok := d.getMsg(chat, after)
	if !ok {
		return nil
	}
	rows, err := d.Query(`SELECT `+msgCols+` FROM msgs WHERE chat = ?1 AND (ts > ?2 OR (ts = ?2 AND rowid > (SELECT rowid FROM msgs WHERE chat = ?1 AND id = ?3))) ORDER BY ts, rowid LIMIT ?4`,
		chat, b.ts, after, limit)
	if err != nil {
		return nil
	}
	defer rows.Close()
	var out []msgRow
	for rows.Next() {
		if r, err := scanMsg(rows); err == nil {
			out = append(out, r)
		}
	}
	return out
}

func (d *db) lastMsg(chat string) (msgRow, bool) {
	r, err := scanMsg(d.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE chat = ? ORDER BY ts DESC, rowid DESC LIMIT 1`, chat))
	return r, err == nil
}

func (d *db) oldestMsg(chat string) (msgRow, bool) {
	r, err := scanMsg(d.QueryRow(`SELECT `+msgCols+` FROM msgs WHERE chat = ? ORDER BY ts ASC, rowid ASC LIMIT 1`, chat))
	return r, err == nil
}

func (d *db) deleteMsg(chat, id string) {
	d.Exec(`DELETE FROM msgs WHERE chat = ? AND id = ?`, chat, id)
	d.Exec(`DELETE FROM reactions WHERE chat = ? AND msg = ?`, chat, id)
}

type chatRow struct {
	jid, name string
	ts        int64
	unread    int
	archived  bool
}

// upsertChat records a chat: a newer time, a known name, the unread count
// when `unread` >= 0.
func (d *db) upsertChat(jid, name string, ts int64, unread int, archived bool) {
	d.Exec(`INSERT INTO chats (jid, name, ts, unread, archived) VALUES (?,?,?,?,?)
ON CONFLICT (jid) DO UPDATE SET name = CASE WHEN excluded.name != '' THEN excluded.name ELSE chats.name END,
  ts = MAX(chats.ts, excluded.ts), unread = CASE WHEN ? >= 0 THEN excluded.unread ELSE chats.unread END,
  archived = excluded.archived`, jid, name, ts, max(unread, 0), archived, unread)
}

func (d *db) bumpUnread(jid string, n int) {
	if n == 0 {
		d.Exec(`UPDATE chats SET unread = 0 WHERE jid = ?`, jid)
	} else {
		d.Exec(`UPDATE chats SET unread = unread + ? WHERE jid = ?`, n, jid)
	}
}

// readUpTo: read elsewhere up to time ts; at most what came later is still
// unread. True when that changed the count.
func (d *db) readUpTo(jid string, ts int64) bool {
	r, err := d.Exec(`UPDATE chats SET unread = (SELECT COUNT(*) FROM msgs WHERE chat = ?1 AND from_me = 0 AND ts > ?2)
WHERE jid = ?1 AND unread > (SELECT COUNT(*) FROM msgs WHERE chat = ?1 AND from_me = 0 AND ts > ?2)`, jid, ts)
	if err != nil {
		return false
	}
	n, _ := r.RowsAffected()
	return n > 0
}

func (d *db) chat(jid string) (chatRow, bool) {
	var c chatRow
	err := d.QueryRow(`SELECT jid, name, ts, unread, archived FROM chats WHERE jid = ?`, jid).Scan(&c.jid, &c.name, &c.ts, &c.unread, &c.archived)
	return c, err == nil
}

func (d *db) chats() []chatRow {
	rows, err := d.Query(`SELECT jid, name, ts, unread, archived FROM chats ORDER BY ts DESC`)
	if err != nil {
		return nil
	}
	defer rows.Close()
	var out []chatRow
	for rows.Next() {
		var c chatRow
		if rows.Scan(&c.jid, &c.name, &c.ts, &c.unread, &c.archived) == nil {
			out = append(out, c)
		}
	}
	return out
}

func (d *db) setReaction(chat, msg, sender, emoji string) {
	if emoji == "" {
		d.Exec(`DELETE FROM reactions WHERE chat = ? AND msg = ? AND sender = ?`, chat, msg, sender)
		return
	}
	d.Exec(`INSERT INTO reactions (chat, msg, sender, emoji) VALUES (?,?,?,?)
ON CONFLICT (chat, msg, sender) DO UPDATE SET emoji = excluded.emoji`, chat, msg, sender, emoji)
}

// reactions: [{"emoji","count","mine"}], most used first.
func (d *db) reactions(chat, msg string, mine func(string) bool) []map[string]any {
	rows, err := d.Query(`SELECT sender, emoji FROM reactions WHERE chat = ? AND msg = ?`, chat, msg)
	if err != nil {
		return []map[string]any{}
	}
	defer rows.Close()
	type agg struct {
		n    int
		mine bool
	}
	by := map[string]*agg{}
	var order []string
	for rows.Next() {
		var s, e string
		if rows.Scan(&s, &e) != nil {
			continue
		}
		a := by[e]
		if a == nil {
			a = &agg{}
			by[e] = a
			order = append(order, e)
		}
		a.n++
		a.mine = a.mine || mine(s)
	}
	sort.SliceStable(order, func(i, j int) bool { return by[order[i]].n > by[order[j]].n })
	out := []map[string]any{}
	for _, e := range order {
		out = append(out, map[string]any{"emoji": e, "count": by[e].n, "mine": by[e].mine})
	}
	return out
}

func (d *db) setName(jid, name string) {
	if name != "" {
		d.Exec(`INSERT INTO names (jid, name) VALUES (?,?) ON CONFLICT (jid) DO UPDATE SET name = excluded.name`, jid, name)
	}
}

func (d *db) name(jid string) string {
	var n string
	d.QueryRow(`SELECT name FROM names WHERE jid = ?`, jid).Scan(&n)
	return n
}
