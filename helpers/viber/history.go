// The chats from before this computer was linked. They are only on the
// phone: it is asked for them, its owner agrees there, and it leaves an
// encrypted archive of them with Viber's media server.
package main

import (
	"archive/zip"
	"bufio"
	"cmp"
	"context"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
)

// What devices of one account say to each other.
const (
	msgToDevices   = 483
	msgFromDevice  = 485
	devicesPlain   = 4 // a flag: not encrypted
	maxArchive     = 4 << 30
	maxOldMessages = 5_000_000
)

// The store's note of how far this is: "" never asked, "asked", "refused",
// "done".
const oldChats = "old chats"

type fromDevice struct {
	session uint32
	head    keyHeader
	body    sealed
	token   int64
	flags   int64
	file    string
}

func readFromDevice(b []byte) (*fromDevice, error) {
	r := &reader{b: b}
	r.skip(20)
	m := &fromDevice{body: sealed{r.bytes32(), r.raw(16)}, head: readKeyHeader(r), session: r.u32()}
	r.u16()
	m.token = r.i64()
	m.flags, m.file = r.i64Or(), r.strOr()
	return m, r.err
}

// toDevices tells the account's other devices something.
func (a *app) toDevices(c *client, what obj) error {
	key, seq := random(16), c.next()
	body := seal(key, []byte(toJSON(what)), dataNonce)
	var heads []sessionHeader
	err := a.store.do(func(t *tx) error {
		all, err := t.sessions(a.me)
		if err != nil {
			return err
		}
		if len(all) == 0 {
			return errors.New("no keys for the phone yet")
		}
		for i := range all {
			var h sessionHeader
			if all[i], h, err = all[i].wrap(key); err != nil {
				return err
			}
			heads = append(heads, h)
		}
		return t.moveSessions(a.me, all...)
	})
	if err != nil {
		return err
	}
	return c.send(newFrame(msgToDevices, func(w *writer) {
		w.raw(c.cred.udid).bytes32(body.text).raw(body.tag).headers(heads).u16(0).i64(1).u32(seq).i64(0)
	}))
}

func (a *app) listenDevices(c *client, k *keys) {
	c.on[484] = func([]byte) error { return nil } // the server has it
	c.on[msgFromDevice] = func(body []byte) error {
		m, err := readFromDevice(body)
		if err != nil {
			return err
		}
		var text []byte
		err = a.change(func(b *batch) error {
			fresh, err := b.t.isNew(m.token)
			// what is not encrypted may be from anybody
			if err != nil || !fresh || m.flags&devicesPlain != 0 {
				return err
			}
			s, ok := b.t.session(a.me, m.session)
			if !ok {
				return fmt.Errorf("%w: no session with that device", errDecrypt)
			}
			s, key, err := s.unwrap(m.head)
			if err != nil {
				return err
			}
			if text, err = m.body.open(key, dataNonce); err != nil {
				return err
			}
			return b.t.moveSessions(a.me, s)
		})
		if unreadable(err) {
			logf("from another device: %v", err)
			a.repairKeys(c, k, a.me, m.session, m.token)
		} else if err != nil {
			return err
		}
		if text != nil {
			a.deviceSays(c, text, m.file)
		}
		return c.send(udidTokenAck(486, c.cred.udid, m.token))
	}
}

func (a *app) syncWord(c *client, action string) obj {
	w := obj{"Type": "SyncHistory", "Action": action, "SecondaryID": hex.EncodeToString(c.cred.udid)}
	if action == "Request" {
		w["MyNotes"] = true
	}
	return w
}

func sayLog(format string, args ...any) {
	emit(event{"ev": "log", "text": "Viber: " + fmt.Sprintf(format, args...)})
}

func (a *app) setOldChats(state string) {
	a.logged("store", a.store.do(func(t *tx) error { return t.setMeta(oldChats, state) }))
}

// askPhone: is the phone there? When it answers, deviceSays goes on.
func (a *app) askPhone(c *client) {
	a.mu.Lock()
	if a.calling || a.fetching {
		a.mu.Unlock()
		return
	}
	a.calling = true
	pause, patience := a.phonePause, a.phonePatience
	a.mu.Unlock()
	still := func() bool { a.mu.Lock(); defer a.mu.Unlock(); return a.calling }
	defer func() { a.mu.Lock(); a.calling = false; a.mu.Unlock() }()
	// right after linking the keys may still be on their way
	for end := time.Now().Add(patience); time.Now().Before(end); time.Sleep(patience / 100) {
		if get(a.store, func(t *tx) bool { all, _ := t.sessions(a.me); return len(all) > 0 }) {
			break
		}
	}
	// one asked for before would make the phone refuse this one
	err := a.toDevices(c, a.syncWord(c, "Canceled"))
	time.Sleep(pause)
	for range 3 {
		if err == nil {
			err = a.toDevices(c, a.syncWord(c, "Handshake"))
		}
		if err != nil {
			logf("old chats: %v", err)
			sayLog("the phone can't be asked for the older chats now: %v", err)
			return
		}
		for end := time.Now().Add(patience); time.Now().Before(end); time.Sleep(patience / 100) {
			if !still() {
				return
			}
		}
	}
	sayLog("the phone did not answer. For the older chats open Viber there, then press a, and h on the Viber account")
}

// deviceSays: another device of the account has said something.
func (a *app) deviceSays(c *client, text []byte, file string) {
	var m struct {
		Type, Action, SecondaryID, Status, DownloadID, DownloadEP, ErrorString words
		Progress                                                               num
	}
	if err := json.Unmarshal(text, &m); err != nil || m.Type != "SyncHistory" {
		return // other things devices tell each other
	}
	if m.SecondaryID != "" && !strings.EqualFold(string(m.SecondaryID), hex.EncodeToString(c.cred.udid)) {
		return // meant for another computer
	}
	logf("old chats: the phone says %s %s", m.Action, m.Status)
	if m.Action == "Handshake" {
		a.mu.Lock()
		called := a.calling
		a.calling = false
		a.mu.Unlock()
		if !called {
			return
		}
		a.setOldChats("asked")
		if err := a.toDevices(c, a.syncWord(c, "Request")); err != nil {
			logf("old chats: %v", err)
			a.setOldChats("")
			return
		}
		sayLog("open Viber on your phone and agree to give this computer the older chats")
		return
	}
	a.mu.Lock()
	called := a.calling
	a.mu.Unlock()
	if called || get(a.store, func(t *tx) string { return t.meta(oldChats) }) != "asked" {
		return // about one asked for before, or not asked for at all
	}
	switch m.Action {
	case "Reply":
		if strings.EqualFold(string(m.Status), "Accepted") || m.Status == "1" {
			sayLog("the phone prepares the older chats, keep Viber open there")
			return
		}
		a.setOldChats("refused")
		sayLog("the phone said no to the older chats. To ask again press a, and h on the Viber account")
	case "Accepted":
		sayLog("the phone prepares the older chats, keep Viber open there")
	case "Progress", "Progress changed":
		sayLog("the phone prepares the older chats: %d%%", int64(m.Progress))
	case "Canceled", "Error":
		a.setOldChats("refused")
		logf("old chats: %s", m.ErrorString)
		sayLog("the phone did not finish the older chats. To ask again press a, and h on the Viber account")
	case "Completed":
		id := first(string(m.DownloadID), file)
		if id == "" {
			a.setOldChats("done")
			sayLog("the phone has no older chats")
			return
		}
		at := archivePlace{id, string(m.DownloadEP)}
		a.logged("store", a.store.do(func(t *tx) error {
			return errors.Join(t.setMeta("archive", toJSON(at)), t.setMeta(oldChats, "done"))
		}))
		go a.fetchOld(c, at)
	}
}

type archivePlace struct{ ID, Key string }

// oldChatsOnStart: once after linking the phone is asked without being told
// to; and an archive that was not finished is fetched again.
func (a *app) oldChatsOnStart(c *client) {
	a.mu.Lock()
	done := a.askedPhone
	a.askedPhone = true
	a.mu.Unlock()
	if done {
		return
	}
	var at archivePlace
	state := get(a.store, func(t *tx) string {
		_ = json.Unmarshal([]byte(t.meta("archive")), &at)
		return t.meta(oldChats)
	})
	if at.ID != "" {
		a.fetchOld(c, at)
	} else if state == "" {
		a.askPhone(c)
	}
}

func (a *app) fetchOld(c *client, at archivePlace) {
	a.mu.Lock()
	busy := a.fetching
	a.fetching = true
	media := a.media
	a.mu.Unlock()
	if busy {
		return
	}
	defer func() { a.mu.Lock(); a.fetching = false; a.mu.Unlock() }()
	path := filepath.Join(a.dir, "files", "old-chats.zip")
	defer func() { a.logged("the archive", removeIfThere(path)) }()
	n, err := func() (int, error) {
		key := decodeMediaKey(at.Key)
		if key == nil {
			return 0, errors.New("the phone gave no key for them")
		}
		ctx, cancel := context.WithTimeout(a.ctx, time.Hour)
		defer cancel()
		sayLog("fetching the older chats…")
		var err error
		for i := range 4 {
			// it may take a moment to get there
			time.Sleep(time.Duration(i) * a.phonePause * 2)
			if err = media.archive(ctx, at.ID, key, path); err == nil {
				return a.takeOld(c, path)
			}
			logf("old chats: %v", err)
		}
		return 0, err
	}()
	a.logged("store", a.store.do(func(t *tx) error { return t.setMeta("archive", "") }))
	if err != nil {
		logf("old chats: %v", err)
		sayLog("the older chats could not be fetched (%v). To ask the phone again press a, and h on the Viber account", err)
		return
	}
	sayLog("%d older messages are here", n)
}

// oldMessage: one of the archive. It is like the unencrypted messages of
// the server, with the key of a file besides.
type oldMessage struct {
	group     int64 // 0: from a chat with one person
	groupName string
	groupType int
	who       string // the sender, or the other person of the chat
	name      string
	token     int64
	at        int64
	flags     uint32
	timer     int
	w         wire
	left      int // bytes nobody knows the meaning of
}

func (r *reader) oldKey() *mediaKey {
	if len(r.b) < 34 {
		return nil
	}
	k := &mediaKey{key: r.raw(16), digest: r.raw(16)}
	if k.flags = int32(r.u16()); !k.usable() {
		return nil
	}
	return k
}

func readOldDirect(b []byte) (*oldMessage, error) {
	r := &reader{b: b}
	m := &oldMessage{who: r.str()}
	r.skip(20)
	m.token = r.i64()
	m.w.text = r.str()
	m.at = r.ms()
	m.flags = r.u32()
	r.u32()
	m.w.lon, m.w.lat, m.w.media = r.i32(), r.i32(), r.u8()
	m.w.bucket, m.w.download, m.w.thumb = r.str(), r.str(), r.bytes()
	m.name = r.str()
	r.i64()
	m.w.duration = r.u32()
	r.u32()
	m.w.info = r.str()
	if r.err != nil {
		return nil, r.err
	}
	m.w.key = r.oldKey()
	r.u16Or()
	m.timer = int(r.u32Or())
	if last := r.strOr(); known(m.who) == "" {
		m.who = first(known(m.name), known(last))
	}
	m.left = len(r.b)
	return m, r.err
}

func readOldGroup(b []byte) (*oldMessage, error) {
	r := &reader{b: b}
	r.skip(20)
	m := &oldMessage{group: r.i64(), groupName: r.str(), token: r.i64(), who: r.str()}
	m.w.text = r.str()
	m.at = r.ms()
	m.flags = r.u32()
	r.u32()
	m.name = r.str()
	r.i64()
	m.w.lon, m.w.lat, m.w.media = r.i32(), r.i32(), r.u8()
	m.w.bucket, m.w.download, m.w.thumb = r.str(), r.str(), r.bytes()
	m.w.duration = r.u32()
	r.u32()
	m.w.info = r.str()
	if r.err != nil {
		return nil, r.err
	}
	r.u32Or()
	m.w.key = r.oldKey()
	r.u16Or()
	m.timer = int(r.u32Or())
	m.groupType = r.u8Or(0)
	m.left = len(r.b)
	return m, r.err
}

const (
	groupCommunity = 2
	groupChannel   = 3
	groupNotes     = 5
	// ours: sent from a device of the account, or marked as delivered
	oldOurs = fromOwnDevice | 0x20
	// longer than Viber has; a number there would mean something else
	maxTimer = 366 * 24 * 3600
)

func known(id string) string {
	if id == "unknown_number" {
		return ""
	}
	return id
}

var (
	bareNumber = regexp.MustCompile(`^\d{7,15}$`)
	memberID   = regexp.MustCompile(`^[A-Za-z0-9+/]{22}==$`)
)

// tidy puts the message in the form the rest of this program has.
func (m *oldMessage) tidy() bool {
	m.who = known(m.who)
	if bareNumber.MatchString(m.who) {
		m.who = "+" + m.who
	}
	if m.name = known(m.name); m.name == m.who || memberID.MatchString(m.name) || phoneNumber.MatchString(m.name) || bareNumber.MatchString(m.name) {
		m.name = ""
	}
	if m.token == 0 {
		if m.at == 0 {
			return false
		}
		// one of its own that is the same the next time, in its place in time
		sum := hash([]byte(fmt.Sprint(m.group, "|", m.who, "|", m.at, "|", m.w.media, "|", m.w.text)))
		m.token = (m.at-0x4400000000)<<22 | int64(binary.LittleEndian.Uint32(sum)&(1<<22-1))
	} else {
		m.at = acceptedAt(m.token, m.at)
	}
	if m.timer < 0 || m.timer > maxTimer {
		m.timer = 0
	}
	switch m.w.media {
	case mediaPhoto, mediaVideo, mediaOldVoice, mediaFile, mediaOldRound:
		// how the sender knows the file, not how it is fetched
		if n, err := strconv.ParseUint(m.w.download, 10, 64); err == nil && len(m.w.download) >= 10 {
			m.w.object, m.w.download = int64(n), ""
		}
	}
	// a time that can't be means that the rest was not understood either
	if m.at < 1291161600000 || m.at > time.Now().UnixMilli()+48*3600*1000 {
		return false
	}
	return m.group != 0 || m.who != ""
}

// shape of a record for the log: where text, zeros and other bytes are, and
// nothing of what they say.
func shape(b []byte) string {
	out := make([]byte, 0, 300)
	for _, c := range b[:min(len(b), 300)] {
		switch {
		case c == 0:
			out = append(out, '0')
		case c >= ' ' && c < 0x7f:
			out = append(out, 'a')
		default:
			out = append(out, 'x')
		}
	}
	return string(out)
}

// eachOld goes through the messages of an archive.
func eachOld(z *zip.ReadCloser, do func(m *oldMessage, record []byte) error) error {
	n := 0
	for _, f := range z.File {
		name := strings.ToLower(f.Name)
		read := readOldDirect
		switch {
		case strings.Contains(name, "group_messages") || strings.Contains(name, "groupmessages"):
			read = readOldGroup
		case !strings.Contains(name, "messages"):
			continue
		}
		in, err := f.Open()
		if err != nil {
			return err
		}
		err = func() error {
			defer in.Close()
			r := bufio.NewReaderSize(in, 1<<20)
			var size [2]byte
			for {
				if _, err := io.ReadFull(r, size[:]); err != nil {
					if err == io.EOF {
						return nil
					}
					return err
				}
				b := make([]byte, binary.LittleEndian.Uint16(size[:]))
				if len(b) == 0 {
					return nil
				}
				if _, err := io.ReadFull(r, b); err != nil {
					return err
				}
				if n++; n > maxOldMessages {
					return errors.New("too many messages")
				}
				m, err := read(b)
				if err != nil {
					m = nil // one damaged message must not cost the others
				}
				if err := do(m, b); err != nil {
					return err
				}
			}
		}()
		if err != nil {
			return fmt.Errorf("a damaged part of the archive: %w", err)
		}
	}
	return nil
}

// taking: what is known while an archive is stored.
type taking struct {
	fresh map[int64]bool // stored from this archive
	later []*oldMessage  // edits and reactions, for when all else is there
	chats map[string]*takenChat
}

type takenChat struct {
	newest int64 // of what was stored
	unread int64 // the oldest that came since linking and was not read yet
}

// takeOld stores the messages of an archive. What is here already stays: it
// may have been edited since.
func (a *app) takeOld(c *client, path string) (int, error) {
	z, err := zip.OpenReader(path)
	if err != nil {
		return 0, fmt.Errorf("the archive can't be opened: %w", err)
	}
	defer z.Close()
	for _, f := range z.File {
		logf("old chats: a part of %d bytes: %s", f.UncompressedSize64, partName(f.Name))
	}
	a.learnNumbers(c, z)
	t := &taking{fresh: map[int64]bool{}, chats: map[string]*takenChat{}}
	var some []*oldMessage
	bad, left := 0, map[int]int{}
	store := func() error {
		err := a.change(func(b *batch) error {
			b.quiet = true
			for _, m := range some {
				if err := a.takeOne(b, t, m); err != nil {
					return err
				}
			}
			return nil
		})
		some = some[:0]
		return err
	}
	err = eachOld(z, func(m *oldMessage, record []byte) error {
		if m == nil || !m.tidy() {
			if bad++; bad <= 5 {
				logf("old chats: not understood: %d bytes %s", len(record), shape(record))
			}
			return nil
		}
		left[m.left]++
		if some = append(some, m); len(some) < 500 {
			return nil
		}
		return store()
	})
	if e := store(); err == nil {
		err = e
	}
	logf("old chats: %d messages new, %d not understood, %d edits and reactions; bytes left over: %v", len(t.fresh), bad, len(t.later), left)
	slices.SortStableFunc(t.later, func(x, y *oldMessage) int { return cmp.Compare(x.token, y.token) })
	for later := range slices.Chunk(t.later, 500) {
		if err == nil {
			err = a.change(func(b *batch) error {
				b.quiet = true
				for _, m := range later {
					x := decodeMessage(&m.w)
					ch, o := a.placeOf(b, m)
					if err := a.apply(b, ch, x, o); err != nil {
						return err
					}
				}
				return nil
			})
		}
	}
	// also when the rest was damaged: what is stored is shown
	e := a.change(func(b *batch) error {
		for id, taken := range t.chats {
			ch, ok := b.t.chat(id)
			if !ok {
				continue
			}
			// it was read on the phone
			if taken.unread != 0 {
				taken.newest = min(taken.newest, taken.unread-1)
			}
			if taken.newest > ch.read {
				ch.read = taken.newest
				if err := b.t.putChat(ch); err != nil {
					return err
				}
			}
			b.chat(id)
		}
		return nil
	})
	emit(event{"ev": "history_new"})
	a.sweep()
	go a.learnOldGroups(c, t)
	return len(t.fresh), errors.Join(err, e)
}

// partName: for the log, without what may be private in it.
func partName(s string) string {
	return regexp.MustCompile(`\d{5,}`).ReplaceAllString(filepath.Base(s), "N")
}

func (a *app) placeOf(b *batch, m *oldMessage) (chat, origin) {
	who := b.t.resolve(m.who)
	o := origin{token: m.token, sender: a.self(who), at: m.at, timer: m.timer, thumb: m.w.thumb}
	if m.flags&oldOurs != 0 || m.groupType == groupNotes || (m.group != 0 && who == a.phone()) {
		o.sender = ""
	}
	if m.group == 0 {
		return b.t.direct(who), o
	}
	ch := b.t.grouped(m.group)
	if ch.title == "" {
		ch.title = m.groupName
		if m.groupType == groupNotes {
			ch.title = "My Notes"
		}
		ch.community = ch.community || m.groupType == groupCommunity || m.groupType == groupChannel
	}
	return ch, o
}

func (a *app) phone() string {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.acc == nil || a.acc.Phone == "" {
		return "-"
	}
	return "+" + strings.TrimPrefix(a.acc.Phone, "+")
}

func (a *app) takeOne(b *batch, t *taking, m *oldMessage) error {
	x := decodeMessage(&m.w)
	if x.what == "edit" || x.what == "react" {
		if t.fresh[x.token] || !b.t.has(x.token) {
			t.later = append(t.later, m)
		}
		return nil
	}
	if old, ok := b.t.byToken(m.token); ok && old.c.Kind != "unreadable" {
		return nil
	}
	ch, o := a.placeOf(b, m)
	taken := t.chats[ch.id]
	if taken == nil {
		taken = &takenChat{}
		_ = b.t.QueryRow(`SELECT coalesce(min(token), 0) FROM msgs WHERE chat = ? AND sender != '' AND token > ?`, ch.id, ch.read).Scan(&taken.unread)
		t.chats[ch.id] = taken
	}
	if o.sender != "" && m.name != "" {
		// the name they had then: only when there is none
		if p, _ := b.t.contact(o.sender); p.name == "" {
			if p.name = m.name; p.phone == "" && strings.HasPrefix(o.sender, "+") {
				p.phone = o.sender
			}
			if err := b.t.putContact(p); err != nil {
				return err
			}
		}
	} else if p, ok := b.t.contact(ch.id); m.group == 0 && !ok && strings.HasPrefix(ch.id, "+") {
		p.phone = ch.id
		if err := b.t.putContact(p); err != nil {
			return err
		}
	}
	if err := a.apply(b, ch, x, o); err != nil {
		return err
	}
	if x.what != "new" {
		return nil
	}
	if m.timer > 0 && o.sender != "" {
		// it was read long ago; when, is not said
		if err := b.t.run(`UPDATE msgs SET ends = ? WHERE token = ?`, time.Now().UnixMilli()+int64(m.timer)*1000, m.token); err != nil {
			return err
		}
	}
	t.fresh[m.token] = true
	taken.newest = max(taken.newest, m.token)
	return nil
}

func (t *tx) has(token int64) bool { _, ok := t.byToken(token); return ok }

// learnNumbers: the archive names people by their numbers, messages by ids.
func (a *app) learnNumbers(c *client, z *zip.ReadCloser) {
	seen := map[string]bool{}
	_ = eachOld(z, func(m *oldMessage, _ []byte) error {
		if m != nil && m.group == 0 && m.tidy() && phoneNumber.MatchString(m.who) {
			seen[m.who] = true
		}
		return nil
	})
	var wanted []string
	a.logged("store", a.store.do(func(t *tx) error {
		for n := range seen {
			if t.resolve(n) == n {
				wanted = append(wanted, n)
			}
		}
		return nil
	}))
	slices.Sort(wanted)
	if wanted = wanted[:min(len(wanted), 500)]; len(wanted) > 0 {
		_, _ = a.lookUp(c, wanted, false)
	}
}

// learnOldGroups asks what the groups only the archive knows are called and
// who is in them, one after another.
func (a *app) learnOldGroups(c *client, t *taking) {
	for id := range t.chats {
		n := get(a.store, func(t *tx) int64 {
			ch, _ := t.chat(id)
			if all, _ := t.members(id); len(all) > 0 || ch.title == "My Notes" {
				return 0
			}
			return ch.group
		})
		if n != 0 && a.groupLookups.try(n) {
			_, err := a.refreshGroup(a.ctx, c, n)
			a.logged("a group", err)
		}
	}
}

// whereFile: old messages name a file as its sender knew it; the server says
// under what name others get it.
func (a *app) whereFile(ctx context.Context, c *client, f *remoteFile, chat chat) (string, error) {
	media := map[int]int{fileDocument: mediaFile, filePhoto: mediaPhoto, fileVideo: mediaVideo, fileSpeex: mediaOldVoice}[f.Kind]
	kind := 0
	if chat.community {
		kind = 2
	} else if chat.group != 0 {
		kind = 1
	}
	seq := c.next()
	got, err := c.ask(ctx, newFrame(528, func(w *writer) { w.u32(seq).u16(1).i64(f.Object).u8(media).u8(kind) }), func(f frame) bool {
		r := reader{b: f.body}
		return f.kind == 529 && r.u32() == seq && r.err == nil
	})
	if err != nil {
		return "", err
	}
	r := reader{b: got.body}
	r.u32()
	if status, n := r.u32(), r.u16(); status != 0 || n == 0 {
		return "", errors.New("Viber does not keep the file any more")
	}
	r.i64()
	id := r.str()
	if r.err != nil || id == "" {
		return "", errors.New("Viber does not keep the file any more")
	}
	return id, nil
}

func (a *app) cmdOldChats() {
	c := a.client()
	if c == nil {
		emitErr("", "Viber is not signed in")
		return
	}
	sayLog("asking the phone for the older chats…")
	a.askPhone(c)
}

// left behind by a crash
func dropArchive(dir string) {
	_ = os.Remove(filepath.Join(dir, "files", "old-chats.zip"))
}
