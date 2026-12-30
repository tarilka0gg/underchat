// Talking to the chat server: a Matrix server of Reddit's own, with its ways.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

type apiError struct {
	status int
	Code   string `json:"errcode"`
	Text   string `json:"error"`
	Wait   int64  `json:"retry_after_ms"`
}

func (e *apiError) Error() string {
	if e.Text != "" {
		return e.Text
	}
	if e.Code != "" {
		return e.Code
	}
	return "answer " + strconv.Itoa(e.status)
}

func statusOf(err error) int {
	var e *apiError
	if errors.As(err, &e) {
		return e.status
	}
	return 0
}

const loginPath = "/_matrix/client/v3/login"

// call makes one request to the chat server. A chat key it no longer takes
// is renewed once; when it is too busy, the request waits as long as it asks.
func (a *app) call(ctx context.Context, method, path string, in, into any) error {
	var body []byte
	if in != nil {
		var err error
		if body, err = json.Marshal(in); err != nil {
			return err
		}
	}
	b, err := a.request(ctx, method, path, "application/json", body)
	if err != nil {
		return err
	}
	if into == nil {
		return nil
	}
	return json.Unmarshal(b, into)
}

func (a *app) request(ctx context.Context, method, path, kind string, body []byte) ([]byte, error) {
	renewed := false
	for try := 0; ; try++ {
		token := ""
		if path != loginPath {
			if err := a.ensureToken(ctx, ""); err != nil {
				return nil, err
			}
			a.mu.Lock()
			token = a.ses.Token
			a.mu.Unlock()
		}
		b, err := a.once(ctx, method, path, kind, body, token)
		var e *apiError
		if !errors.As(err, &e) {
			return b, err
		}
		switch {
		case e.status == http.StatusUnauthorized && token != "" && !renewed:
			renewed = true
			if err := a.ensureToken(ctx, token); err != nil {
				return nil, err
			}
		case e.status == http.StatusTooManyRequests && try < 4:
			wait := time.Duration(e.Wait) * time.Millisecond
			if wait <= 0 {
				wait = time.Second << try
			}
			select {
			case <-time.After(min(wait, 30*time.Second)):
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		default:
			return nil, err
		}
	}
}

func (a *app) once(ctx context.Context, method, path, kind string, body []byte, token string) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, method, a.hs+path, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	if body != nil {
		req.Header.Set("Content-Type", kind)
	}
	req.Header.Set("User-Agent", userAgent)
	resp, err := a.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	b, err := io.ReadAll(io.LimitReader(resp.Body, 64<<20))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode/100 != 2 {
		e := &apiError{}
		_ = json.Unmarshal(b, e)
		e.status = resp.StatusCode
		return nil, e
	}
	return b, nil
}

func roomPath(room, rest string) string {
	return "/_matrix/client/v3/rooms/" + url.PathEscape(room) + rest
}

// A Matrix event, as far as chats need it.
type mxEvent struct {
	Type     string          `json:"type"`
	ID       string          `json:"event_id"`
	Sender   string          `json:"sender"`
	StateKey *string         `json:"state_key"`
	Time     int64           `json:"origin_server_ts"`
	Redacts  string          `json:"redacts"`
	Content  json.RawMessage `json:"content"`
	Unsigned struct {
		Redacted  json.RawMessage `json:"redacted_because"`
		Relations struct {
			Profile *profile `json:"com.reddit.profile"`
		} `json:"m.relations"`
	} `json:"unsigned"`
}

type relation struct {
	Type    string `json:"rel_type"`
	EventID string `json:"event_id"`
	Key     string `json:"key"`
	Reply   struct {
		EventID string `json:"event_id"`
	} `json:"m.in_reply_to"`
}

// Reddit's own event with a person's name and picture; it belongs to the
// sender of the message it relates to.
type profile struct {
	Username  string   `json:"username"`
	Icon      string   `json:"icon_url"`
	Snoovatar string   `json:"snoovatar_url"`
	Relates   relation `json:"m.relates_to"`
}

func (p *profile) picture() string {
	if p.Icon != "" {
		return p.Icon
	}
	return p.Snoovatar
}

type content struct {
	MsgType    string   `json:"msgtype"`
	Body       string   `json:"body"`
	Filename   string   `json:"filename"`
	URL        string   `json:"url"`
	NSFW       bool     `json:"com.reddit.nsfw_image"`
	Blurred    string   `json:"com.reddit.blurred_url"`
	Relates    relation `json:"m.relates_to"`
	Name       string   `json:"name"`
	Topic      string   `json:"topic"`
	Membership string   `json:"membership"`
	Display    string   `json:"displayname"`
	Direct     bool     `json:"is_direct"`
	Hidden     bool     `json:"hidden"`
	Status     string   `json:"status"`
	Redacts    string   `json:"redacts"`
	UserIDs    []string `json:"user_ids"`
	Info       struct {
		W    int    `json:"w"`
		H    int    `json:"h"`
		Mime string `json:"mimetype"`
	} `json:"info"`
}

type events struct {
	Events []mxEvent `json:"events"`
}

type joinedRoom struct {
	State    events `json:"state"`
	Timeline struct {
		Events  []mxEvent `json:"events"`
		Limited bool      `json:"limited"`
	} `json:"timeline"`
	Ephemeral events `json:"ephemeral"`
	Account   events `json:"account_data"`
	Unread    *struct {
		Count int `json:"notification_count"`
	} `json:"unread_notifications"`
}

type syncAnswer struct {
	Next    string `json:"next_batch"`
	Account events `json:"account_data"`
	Rooms   struct {
		Join   map[string]joinedRoom `json:"join"`
		Invite map[string]struct {
			State events `json:"invite_state"`
		} `json:"invite"`
		Leave map[string]json.RawMessage `json:"leave"`
	} `json:"rooms"`
}

// sync asks for what is new; without a filter, for with any Reddit leaves
// reactions and profiles out.
func (a *app) sync(ctx context.Context, since string, wait time.Duration) (*syncAnswer, error) {
	q := url.Values{"timeout": {strconv.FormatInt(wait.Milliseconds(), 10)}, "set_presence": {"offline"}}
	if since != "" {
		q.Set("since", since)
	}
	ctx, cancel := context.WithTimeout(ctx, wait+time.Minute)
	defer cancel()
	var s syncAnswer
	if err := a.call(ctx, "GET", "/_matrix/client/v3/sync?"+q.Encode(), nil, &s); err != nil {
		return nil, err
	}
	return &s, nil
}

// The token that means there is nothing older: asking from it gives empty
// pages forever.
const roomStart = "t0_0"

// older gives messages before the place `from` ("" = the newest), newest
// first, and the place to go on from ("" at the beginning of the room).
func (a *app) older(ctx context.Context, room, from string, limit int) ([]mxEvent, string, error) {
	q := url.Values{"dir": {"b"}, "limit": {strconv.Itoa(limit)}}
	if from != "" {
		q.Set("from", from)
	}
	var r struct {
		Chunk []mxEvent `json:"chunk"`
		End   string    `json:"end"`
	}
	if err := a.call(ctx, "GET", roomPath(room, "/messages?"+q.Encode()), nil, &r); err != nil {
		return nil, "", err
	}
	if r.End == roomStart || r.End == from || len(r.Chunk) == 0 {
		r.End = ""
	}
	return r.Chunk, r.End, nil
}

func txn() string { return fmt.Sprintf("uc%d", time.Now().UnixNano()) }

// put sends an event into a room and gives its id.
func (a *app) put(ctx context.Context, room, kind string, what any) (string, error) {
	var r struct {
		ID string `json:"event_id"`
	}
	err := a.call(ctx, "PUT", roomPath(room, "/send/"+kind+"/"+txn()), what, &r)
	return r.ID, err
}

// fetchable: pictures come from Reddit's own servers, whatever a message says.
func (a *app) fetchable(raw string) bool {
	if strings.HasPrefix(raw, a.hs+"/") || strings.HasPrefix(raw, a.site+"/") {
		return true
	}
	u, err := url.Parse(raw)
	if err != nil || u.Scheme != "https" || u.User != nil {
		return false
	}
	h := u.Hostname()
	for _, d := range []string{"reddit.com", "redd.it", "redditmedia.com", "redditstatic.com"} {
		if h == d || strings.HasSuffix(h, "."+d) {
			return true
		}
	}
	return false
}

// picture gets a file, without the login: these places are open to all.
func (a *app) picture(ctx context.Context, raw string) ([]byte, error) {
	if !a.fetchable(raw) {
		return nil, fmt.Errorf("not a place Reddit keeps pictures at")
	}
	req, err := http.NewRequestWithContext(ctx, "GET", raw, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", userAgent)
	resp, err := a.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, &apiError{status: resp.StatusCode}
	}
	return io.ReadAll(io.LimitReader(resp.Body, 110<<20))
}

// mediaURL turns "mxc://server/id" into the address of the file.
func (a *app) mediaURL(uri string) string {
	if rest, ok := strings.CutPrefix(uri, "mxc://"); ok {
		server, id, ok := strings.Cut(rest, "/")
		if !ok || id == "" || strings.ContainsAny(id, "/?#") {
			return ""
		}
		return a.hs + "/_matrix/media/v3/download/" + url.PathEscape(server) + "/" + url.PathEscape(id)
	}
	return uri
}

func itoa(n int) string { return strconv.Itoa(n) }
