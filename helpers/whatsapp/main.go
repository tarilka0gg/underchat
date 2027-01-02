// uc-whatsapp: the WhatsApp helper for underchat: login, chats, messages,
// pictures, reactions, typing, calls. See docs/PROTOCOL.md.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/store"
	"go.mau.fi/whatsmeow/store/sqlstore"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	_ "modernc.org/sqlite"
)

var (
	outMu sync.Mutex
	out   = bufio.NewWriter(os.Stdout)
)

func emit(m map[string]any) {
	b, err := json.Marshal(m)
	if err != nil {
		return
	}
	outMu.Lock()
	out.Write(b)
	out.WriteByte('\n')
	out.Flush()
	outMu.Unlock()
}

func auth(state string, kv ...any) {
	m := map[string]any{"ev": "auth", "state": state}
	for i := 0; i+1 < len(kv); i += 2 {
		m[kv[i].(string)] = kv[i+1]
	}
	emit(m)
}

func emitErr(format string, a ...any) {
	emit(map[string]any{"ev": "error", "text": fmt.Sprintf(format, a...)})
}

// emitErrFor: the same, as the answer to the command with this id.
func emitErrFor(id, format string, a ...any) {
	emit(answer(id, map[string]any{"ev": "error", "text": fmt.Sprintf(format, a...)}))
}

// answer marks an event as (part of) the answer to a command with an id.
func answer(id string, ev map[string]any) map[string]any {
	if id != "" {
		ev["for"] = id
	}
	return ev
}

// stderr logger at INFO level.
type errLog struct {
	mod string
	mu  *sync.Mutex
}

func (l errLog) out(level, msg string, a ...any) {
	l.mu.Lock()
	defer l.mu.Unlock()
	fmt.Fprintf(os.Stderr, "%s [%s %s] %s\n", time.Now().Format("15:04:05.000"), l.mod, level, fmt.Sprintf(msg, a...))
}
func (l errLog) Errorf(m string, a ...any) { l.out("ERROR", m, a...) }
func (l errLog) Warnf(m string, a ...any)  { l.out("WARN", m, a...) }
func (l errLog) Infof(m string, a ...any)  { l.out("INFO", m, a...) }
func (l errLog) Debugf(string, ...any)     {}
func (l errLog) Sub(mod string) waLog.Logger {
	return errLog{mod: l.mod + "/" + mod, mu: l.mu}
}

type app struct {
	dir  string
	log  waLog.Logger
	mu   sync.Mutex // guards the fields below
	cont *sqlstore.Container
	dev  *store.Device
	cli  *whatsmeow.Client
	// login in progress
	busy  bool
	ready bool

	store *db
	// chats the UI asked history of (history from the phone goes to them)
	asked map[string]bool
	// the oldest message older history was asked for, by chat
	requested map[string]string
	fetching  map[string]bool
	noPicture map[string]bool
	// private chats whose online state is wanted; online once marked so
	watched   map[string]bool
	online    bool
	presences int

	calls calls
}

func (a *app) dbPath() string { return filepath.Join(a.dir, "wa.db") }

// open (re)creates the store and client.
func (a *app) open(ctx context.Context) error {
	dsn := fmt.Sprintf("file:%s?_pragma=foreign_keys(1)&_pragma=busy_timeout(5000)", a.dbPath())
	c, err := sqlstore.New(ctx, "sqlite", dsn, a.log.Sub("DB"))
	if err != nil {
		return err
	}
	d, err := c.GetFirstDevice(ctx)
	if err != nil {
		c.Close()
		return err
	}
	cli := whatsmeow.NewClient(d, a.log.Sub("Client"))
	cli.AddEventHandler(a.handle)
	a.calls.a = a
	a.calls.hook(cli) // after ours: it looks at a call once we know who calls
	a.cont, a.dev, a.cli = c, d, cli
	a.ready = false
	return nil
}

func (a *app) handle(evt any) {
	switch e := evt.(type) {
	case *events.Connected:
		a.mu.Lock()
		linked := a.dev != nil && a.dev.ID != nil
		if !linked || a.ready {
			a.mu.Unlock()
			// a reconnect: online again, subscriptions again
			if linked {
				go a.goOnline()
			}
			return
		}
		a.ready = true
		name, id := a.dev.PushName, a.dev.ID.User
		a.mu.Unlock()
		auth("ready", "name", name, "id", id)
		a.onReady()
	case *events.LoggedOut:
		a.log.Warnf("logged out remotely: %+v", e)
		a.wipe()
		auth("logged_out")
	case *events.PairError:
		emitErr("pairing failed: %v", e.Error)
	case *events.Receipt:
		a.onReceipt(e)
	case *events.MarkChatAsRead:
		a.onMarkRead(e)
	case *events.Message:
		a.onMessage(e)
	case *events.UndecryptableMessage:
		a.onUnavailable(e)
	case *events.HistorySync:
		a.onHistory(e.Data)
	case *events.CallOffer:
		a.onCallOffer(e)
	case *events.ChatPresence:
		a.onChatPresence(e)
	case *events.Presence:
		a.onPresence(e)
	case *events.PushName:
		a.store.setName(a.canon(e.JID).String(), e.NewPushName)
		if a.isMe(a.canon(e.JID).String()) {
			go a.goOnline()
		}
	case *events.AppStateSyncComplete:
		// our name arrives with the app state after linking
		a.mu.Lock()
		online := a.online
		a.mu.Unlock()
		if !online {
			go a.goOnline()
		}
	case *events.GroupInfo:
		if e.Name != nil {
			a.store.upsertChat(e.JID.String(), e.Name.Name, 0, -1, a.archived(e.JID.String()))
			a.emitChat(e.JID.String())
		}
	case *events.JoinedGroup:
		a.store.upsertChat(e.JID.String(), e.Name, time.Now().Unix(), -1, false)
		a.emitChat(e.JID.String())
	}
}

// wipe disconnects, closes and deletes the session database.
func (a *app) wipe() {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.cli != nil {
		a.cli.Disconnect()
	}
	if a.cont != nil {
		a.cont.Close()
	}
	a.cont, a.dev, a.cli, a.ready = nil, nil, nil, false
	for _, s := range []string{"", "-wal", "-shm", "-journal"} {
		os.Remove(a.dbPath() + s)
	}
}

func (a *app) client() *whatsmeow.Client {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.cli
}

func (a *app) start() {
	ctx := context.Background()
	a.mu.Lock()
	err := a.open(ctx)
	a.mu.Unlock()
	if err != nil {
		emitErr("open store: %v", err)
		return
	}
	cli := a.client()
	if cli.Store.ID == nil {
		auth("need_login", "methods", []string{"qr", "phone"})
		return
	}
	if err := cli.Connect(); err != nil {
		emitErr("connect: %v", err)
		auth("need_login", "methods", []string{"qr", "phone"})
	}
}

func (a *app) needLogin() { auth("need_login", "methods", []string{"qr", "phone"}) }

func (a *app) login(method, phone string) {
	a.mu.Lock()
	if a.busy {
		a.mu.Unlock()
		emitErr("login already in progress")
		return
	}
	if a.cli == nil {
		if err := a.open(context.Background()); err != nil {
			a.mu.Unlock()
			emitErr("open store: %v", err)
			return
		}
	}
	if a.dev.ID != nil {
		a.mu.Unlock()
		emitErr("already linked")
		return
	}
	a.busy = true
	cli := a.cli
	a.mu.Unlock()
	go func() {
		defer func() { a.mu.Lock(); a.busy = false; a.mu.Unlock() }()
		a.runLogin(cli, method, phone)
	}()
}

func (a *app) runLogin(cli *whatsmeow.Client, method, phone string) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	qrc, err := cli.GetQRChannel(ctx)
	if err != nil {
		emitErr("qr channel: %v", err)
		a.needLogin()
		return
	}
	if err := cli.Connect(); err != nil {
		emitErr("connect: %v", err)
		a.needLogin()
		return
	}
	paired := false
	for item := range qrc {
		switch item.Event {
		case whatsmeow.QRChannelEventCode:
			if method == "qr" {
				auth("qr", "link", item.Code)
			} else if !paired {
				paired = true
				digits := strings.Map(func(r rune) rune {
					if r >= '0' && r <= '9' {
						return r
					}
					return -1
				}, phone)
				code, err := cli.PairPhone(ctx, digits, true, whatsmeow.PairClientChrome, "Chrome (Linux)")
				if err != nil {
					emitErr("pair phone: %v", err)
					cli.Disconnect()
					a.needLogin()
					return
				}
				auth("pairing_code", "code", code)
			}
		case "success":
			// ready is emitted by the Connected handler once the
			// post-pairing reconnect finishes.
			return
		case "timeout":
			emitErr("login timed out")
			a.needLogin()
			return
		case "error":
			emitErr("login error: %v", item.Error)
		default:
			emitErr("login: %s", item.Event)
			cli.Disconnect()
			a.needLogin()
			return
		}
	}
}

func (a *app) logout() {
	a.calls.hangup()
	if cli := a.client(); cli != nil && cli.Store.ID != nil {
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		if err := cli.Logout(ctx); err != nil {
			emitErr("logout: %v", err)
		}
		cancel()
	}
	a.wipe()
	auth("logged_out")
}

// A command from the app, one a line.
type command struct {
	Cmd     string `json:"cmd"`
	ID      string `json:"id"`
	Method  string `json:"method"`
	Phone   string `json:"phone"`
	Chat    string `json:"chat"`
	Text    string `json:"text"`
	Before  string `json:"before"`
	Around  string `json:"around"`
	After   string `json:"after"`
	More    bool   `json:"more"`
	Limit   int    `json:"limit"`
	Message string `json:"message"`
	ReplyTo string `json:"reply_to"`
	Path    string `json:"path"`
	// the text under a file being sent; for an edit the app says here whether
	// the message has a caption (true or false), which only Telegram needs
	Caption any    `json:"caption"`
	File    string `json:"file"`
	Emoji   string `json:"emoji"`
	On      *bool  `json:"on"`
	Query   string `json:"query"`
	// people picked with @: the text put in the line, and who
	Mentions []mention `json:"mentions"`
	// calls: devices, and how the microphone is cleaned
	Input  string `json:"input"`
	Output string `json:"output"`
	Mode   string `json:"mode"`
	Sample string `json:"sample"`
	Learn  bool   `json:"learn"`
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: uc-whatsapp <dir>")
		os.Exit(2)
	}
	dir := os.Args[1]
	if err := os.MkdirAll(dir, 0o700); err != nil {
		fmt.Fprintln(os.Stderr, "mkdir:", err)
		os.Exit(1)
	}
	a := &app{dir: dir, log: errLog{mod: "uc-whatsapp", mu: &sync.Mutex{}},
		asked: map[string]bool{}, requested: map[string]string{}, fetching: map[string]bool{}, noPicture: map[string]bool{},
		watched: map[string]bool{}}
	a.calls.a = a
	a.calls.conf.voice = "noise"
	st, err := openDB(dir)
	if err != nil {
		fmt.Fprintln(os.Stderr, "chat store:", err)
		os.Exit(1)
	}
	a.store = st

	// texts go out one at a time, in the order they were written
	texts := make(chan func(), 1024)
	go func() {
		for send := range texts {
			send()
		}
	}()
	sc := bufio.NewScanner(os.Stdin)
	sc.Buffer(nil, 64<<20)
	started := false
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var c command
		if err := json.Unmarshal([]byte(line), &c); err != nil {
			emitErr("bad json: %v", err)
			continue
		}
		switch c.Cmd {
		case "start":
			if started {
				emitErr("already started")
				continue
			}
			started = true
			a.start()
		case "login":
			if !started {
				emitErr("send start first")
				continue
			}
			switch c.Method {
			case "qr":
				a.login("qr", "")
			case "phone":
				if strings.Trim(c.Phone, "+0123456789 -()") != "" || c.Phone == "" {
					emitErr("bad phone number")
					continue
				}
				a.login("phone", c.Phone)
			default:
				emitErr("unknown login method %q", c.Method)
			}
		case "logout":
			a.logout()
		case "history":
			if c.Around != "" || c.After != "" {
				a.cmdNear(c.Chat, c.Around, c.After, c.Limit, c.ID)
				continue
			}
			a.cmdHistory(c.Chat, c.Before, c.Limit, c.ID)
		case "find":
			go a.cmdFind(c.Query, c.More, c.ID)
		case "search":
			go a.cmdSearch(c.Chat, c.Query, c.Limit, c.ID)
		case "send":
			texts <- func() { a.cmdSend(c.Chat, c.Text, c.ReplyTo, c.Mentions, c.ID) }
		case "send_file":
			caption, _ := c.Caption.(string)
			go a.cmdSendFile(c.Chat, c.Path, caption, c.ReplyTo, c.ID)
		case "read":
			a.cmdRead(c.Chat, c.Message)
		case "download":
			a.cmdDownload(c.File)
		case "get":
			if r, ok := a.store.getMsg(c.Chat, c.Message); ok {
				ev := a.msgEvent(r)
				ev["context"] = true
				emit(ev)
			}
		case "edit":
			go a.cmdEdit(c.Chat, c.Message, c.Text)
		case "delete":
			go a.cmdDelete(c.Chat, c.Message)
		case "react":
			go a.cmdReact(c.Chat, c.Message, c.Emoji, c.On == nil || *c.On)
		case "reaction_choices":
			emit(map[string]any{"ev": "reaction_choices", "for": c.Message, "emojis": []string{"👍", "❤️", "😂", "😮", "😢", "🙏"}})
		case "info":
			a.cmdInfo(c.Chat)
		case "members":
			go a.cmdMembers(c.Chat, c.Query)
		case "call":
			go a.calls.call(c.Chat)
		case "answer":
			go a.calls.answer()
		case "hangup":
			go a.calls.hangup()
		case "mute":
			a.calls.mute(c.On == nil || *c.On)
		case "deafen":
			a.calls.deafen(c.On == nil || *c.On)
		case "call_devices":
			a.calls.devices(c.Input, c.Output)
		case "call_voice":
			a.calls.voice(c.Mode, c.Sample, c.Learn)
		case "stickers", "sticker_set", "custom_emoji":
			// not on WhatsApp (the picker stays empty)
		case "quit":
			a.calls.hangup()
			if cli := a.client(); cli != nil {
				cli.Disconnect()
			}
			os.Exit(0)
		default:
			a.log.Infof("unknown cmd %q", c.Cmd)
		}
	}
	a.calls.hangup()
	if cli := a.client(); cli != nil {
		cli.Disconnect()
	}
}
