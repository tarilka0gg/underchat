// uc-reddit: the Reddit helper for underchat: Reddit's chats, on the Matrix
// server they run on. See docs/PROTOCOL.md.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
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

func needLogin() { auth("need_login", "methods", []string{"browser", "token"}) }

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
	fmt.Fprintf(os.Stderr, "%s [uc-reddit] %s\n", time.Now().Format("15:04:05.000"), fmt.Sprintf(format, a...))
}

// A command from the app, one a line.
type command struct {
	Cmd     string `json:"cmd"`
	ID      string `json:"id"`
	Method  string `json:"method"`
	Value   string `json:"value"`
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
	IDs     string `json:"ids"`
	User    string `json:"user"`
}

func (a *app) do(c command, texts chan<- func()) {
	switch c.Cmd {
	case "start":
		go a.start()
	case "login":
		if c.Method == "browser" {
			go a.loginBrowser()
		} else {
			emitErr("", "unknown login method %q", c.Method)
		}
	case "token":
		go a.loginCookie(c.Value)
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
		texts <- func() { a.cmdSend(c) }
	case "send_file":
		texts <- func() { a.cmdSendFile(c) }
	case "read":
		go a.cmdRead(c.Chat, c.Message)
	case "download":
		go a.cmdDownload(c.File)
	case "get":
		go a.cmdGet(c.Chat, c.Message)
	case "edit":
		emitErr(c.ID, "Reddit has no editing of chat messages")
	case "delete":
		go a.cmdDelete(c.Chat, c.Message)
	case "react":
		go a.cmdReact(c.Chat, c.Message, c.Emoji, c.On == nil || *c.On)
	case "reaction_choices":
		a.cmdReactionChoices(c.Message)
	case "custom_emoji":
		for _, key := range strings.Split(c.IDs, ",") {
			if key != "" {
				emit(event{"ev": "custom_emoji", "id": key, "emoji": "·", "media": event{"kind": "sticker", "file": "e:" + key, "w": 48, "h": 48}})
			}
		}
	case "info":
		go a.cmdInfo(c.Chat)
	case "members":
		go a.cmdMembers(c.Chat, c.Query)
	case "quit":
		os.Exit(0)
	default:
		logf("unknown cmd %q", c.Cmd)
	}
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: uc-reddit <dir>")
		os.Exit(2)
	}
	if err := os.MkdirAll(os.Args[1], 0o700); err != nil {
		fmt.Fprintln(os.Stderr, "mkdir:", err)
		os.Exit(1)
	}
	a := newApp(os.Args[1])
	// texts go out one at a time, in the order they were written
	texts := make(chan func(), 1024)
	go func() {
		for send := range texts {
			send()
		}
	}()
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
		a.do(c, texts)
	}
}
