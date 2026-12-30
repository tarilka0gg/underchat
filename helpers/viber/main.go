// uc-viber: the Viber helper for underchat: a computer linked to the phone, as
// Viber for Linux is. See docs/PROTOCOL.md; NOTICE says whose work it is built on.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"strings"
	"sync"
	"time"
)

var (
	outMu sync.Mutex
	out   = bufio.NewWriter(os.Stdout)
)

type event = map[string]any

func emit(m event) {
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
	m := event{"ev": "auth", "state": state}
	for i := 0; i+1 < len(kv); i += 2 {
		m[kv[i].(string)] = kv[i+1]
	}
	emit(m)
}

func needLogin() { auth("need_login", "methods", []string{"qr"}) }

// answer marks an event as (part of) the answer to a command with an id.
func answer(id string, ev event) event {
	if id != "" {
		ev["for"] = id
	}
	return ev
}

func emitErr(id, format string, a ...any) {
	emit(answer(id, event{"ev": "error", "text": fmt.Sprintf(format, a...)}))
}

func logf(format string, a ...any) {
	fmt.Fprintf(os.Stderr, "%s [uc-viber] %s\n", time.Now().Format("15:04:05.000"), fmt.Sprintf(format, a...))
}

// A command from the app, one a line.
type command struct {
	Cmd     string `json:"cmd"`
	ID      string `json:"id"`
	Method  string `json:"method"`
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
	Caption string `json:"caption"`
	File    string `json:"file"`
	Emoji   string `json:"emoji"`
	On      *bool  `json:"on"`
	Query   string `json:"query"`
	User    string `json:"user"`
	Revoke  *bool  `json:"revoke"`

	Options  []string `json:"options"`
	Mentions []struct {
		Text string `json:"text"`
		ID   string `json:"id"`
	} `json:"mentions"`
}

func (a *app) do(c command) {
	switch c.Cmd {
	case "start":
		go a.start()
	case "login":
		if c.Method == "qr" {
			go a.login()
		} else {
			emitErr("", "unknown login method %q", c.Method)
		}
	case "logout":
		a.logout()
	case "history":
		go a.cmdHistory(c)
	case "search":
		go a.cmdSearch(c)
	case "find":
		go a.cmdFind(c)
	case "open_person":
		go a.cmdOpenPerson(c)
	case "send":
		a.cmdSend(c)
	case "send_file":
		a.cmdSendFile(c)
	case "read":
		go a.cmdRead(c.Chat, c.Message)
	case "download":
		go a.cmdDownload(c.File)
	case "get":
		go a.cmdGet(c.Chat, c.Message)
	case "edit":
		go a.cmdEdit(c)
	case "delete":
		go a.cmdDelete(c)
	case "react":
		go a.cmdReact(c)
	case "vote":
		go a.cmdVote(c)
	case "reaction_choices":
		emit(event{"ev": "reaction_choices", "for": c.Message, "emojis": append(slices.Clone(viberReactions), "🔥", "🎉", "🙏", "👎", "💔", "🤔")})
	case "old_chats":
		go a.cmdOldChats()
	case "info":
		go a.cmdInfo(c.Chat)
	case "members":
		go a.cmdMembers(c.Chat, c.Query)
	case "quit":
		a.store.db.Close()
		os.Exit(0)
	default:
		logf("unknown cmd %q", c.Cmd)
	}
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: uc-viber <dir>")
		os.Exit(2)
	}
	if err := os.MkdirAll(os.Args[1], 0o700); err != nil {
		fmt.Fprintln(os.Stderr, "mkdir:", err)
		os.Exit(1)
	}
	a, err := newApp(os.Args[1])
	if err != nil {
		fmt.Fprintln(os.Stderr, "store:", err)
		os.Exit(1)
	}
	sc := bufio.NewScanner(os.Stdin)
	sc.Buffer(nil, 64<<20)
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var c command
		if err := json.Unmarshal([]byte(line), &c); err != nil {
			emitErr("", "bad json: %v", err)
			continue
		}
		a.do(c)
	}
}
