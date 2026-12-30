// Signing in: Reddit has no login for other programs, so the helper takes
// the login of a browser (its `reddit_session` cookie, good for about half a
// year) and has the chat page make a chat key from it, good for a day.
package main

import (
	"context"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"html"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

const userAgent = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"

// What is kept between runs, in <dir>/session.json (0600).
type session struct {
	Cookie  string `json:"cookie"`
	Token   string `json:"token"`
	Expires int64  `json:"expires"`
}

var (
	errSignedOut = errors.New("Reddit says this login has ended: sign in again")
	errBlocked   = errors.New("Reddit blocks this network (its \"network security\" page)")
)

func (a *app) sessionPath() string { return filepath.Join(a.dir, "session.json") }

func (a *app) saveSession(s session) {
	b, _ := json.Marshal(s)
	tmp := a.sessionPath() + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err == nil {
		err = os.Rename(tmp, a.sessionPath())
		if err != nil {
			logf("save session: %v", err)
		}
	}
}

func (a *app) loadSession() (s session, ok bool) {
	b, err := os.ReadFile(a.sessionPath())
	if err != nil {
		return s, false
	}
	return s, json.Unmarshal(b, &s) == nil && s.Cookie != ""
}

// cleanCookie takes a Cookie header, a `reddit_session=…` pair or its bare
// value, and leaves the old chat key out: without it Reddit makes a new one.
func cleanCookie(text string) (string, bool) {
	text = strings.TrimSpace(text)
	if len(text) > 7 && strings.EqualFold(text[:7], "cookie:") {
		text = strings.TrimSpace(text[7:])
	}
	if strings.ContainsAny(text, "\r\n") {
		return "", false
	}
	if !strings.Contains(text, "=") || !strings.Contains(text, "reddit_session=") {
		// the bare value: a JWT or the older "id,date,hash", often %-encoded
		if len(text) < 20 || strings.ContainsAny(text, " ;=") {
			return "", false
		}
		text = "reddit_session=" + text
	}
	var keep []string
	found := false
	for _, pair := range strings.Split(text, ";") {
		pair = strings.TrimSpace(pair)
		name, value, _ := strings.Cut(pair, "=")
		if name == "" || name == "token_v2" {
			continue
		}
		found = found || (name == "reddit_session" && value != "")
		keep = append(keep, pair)
	}
	return strings.Join(keep, "; "), found
}

var rsAppToken = regexp.MustCompile(`<rs-app[^>]*\stoken="([^"]*)"`)

// tokenEnd: when a chat key (a JWT) ends.
func tokenEnd(token string) (int64, bool) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return 0, false
	}
	b, err := base64.RawURLEncoding.DecodeString(strings.TrimRight(parts[1], "="))
	if err != nil {
		return 0, false
	}
	var claims struct {
		Exp float64 `json:"exp"`
	}
	if json.Unmarshal(b, &claims) != nil || claims.Exp == 0 {
		return 0, false
	}
	return int64(claims.Exp), true
}

// newToken loads the chat page with the browser's login; the page carries a
// new chat key, which the chat server then has to be told of.
func (a *app) newToken(ctx context.Context, cookie string) (session, error) {
	s := session{Cookie: cookie}
	resp, body, err := a.web(ctx, a.site+"/chat/", cookie)
	if err != nil {
		return s, err
	}
	if resp.StatusCode != http.StatusOK {
		if strings.Contains(string(body), "network security") {
			return s, errBlocked
		}
		return s, fmt.Errorf("Reddit's chat page answers %s", resp.Status)
	}
	if m := rsAppToken.FindSubmatch(body); m != nil {
		var t struct {
			Token string `json:"token"`
		}
		_ = json.Unmarshal([]byte(html.UnescapeString(string(m[1]))), &t)
		s.Token = t.Token
	}
	for _, c := range resp.Cookies() {
		if c.Name == "token_v2" && s.Token == "" {
			s.Token = c.Value
		}
		// Reddit renews the login itself now and then
		if c.Name == "reddit_session" && len(c.Value) > 20 {
			s.Cookie = replaceCookie(s.Cookie, c.Name, c.Value)
		}
	}
	end, ok := tokenEnd(s.Token)
	if !ok {
		return s, errSignedOut
	}
	s.Expires = end
	in := map[string]any{"type": "com.reddit.token", "token": s.Token, "initial_device_display_name": "underchat"}
	var who struct {
		UserID string `json:"user_id"`
	}
	if err := a.call(ctx, "POST", "/_matrix/client/v3/login", in, &who); err != nil {
		return s, fmt.Errorf("Reddit's chat server refused the login: %w", err)
	}
	return s, nil
}

func replaceCookie(cookie, name, value string) string {
	pairs := strings.Split(cookie, "; ")
	for i, p := range pairs {
		if strings.HasPrefix(p, name+"=") {
			pairs[i] = name + "=" + value
		}
	}
	return strings.Join(pairs, "; ")
}

// web gets a page of reddit.com as the signed-in browser would. The cookie
// goes to reddit.com only.
func (a *app) web(ctx context.Context, url, cookie string) (*http.Response, []byte, error) {
	req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
	if err != nil {
		return nil, nil, err
	}
	req.Header.Set("Cookie", cookie)
	req.Header.Set("User-Agent", userAgent)
	req.Header.Set("Accept", "text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8")
	req.Header.Set("Accept-Language", "en-US,en;q=0.9")
	resp, err := a.http.Do(req)
	if err != nil {
		return nil, nil, err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 8<<20))
	return resp, body, err
}

// ensureToken: a chat key good for a while yet; a new one an hour before the
// old ends, or at once when the server has refused it.
func (a *app) ensureToken(ctx context.Context, refused string) error {
	a.renewing.Lock()
	defer a.renewing.Unlock()
	a.mu.Lock()
	s := a.ses
	a.mu.Unlock()
	if s.Cookie == "" {
		return errSignedOut
	}
	if s.Token != "" && s.Token != refused && time.Until(time.Unix(s.Expires, 0)) > time.Hour {
		return nil
	}
	n, err := a.newToken(ctx, s.Cookie)
	if err != nil {
		// one that still works for a few minutes is better than none
		if s.Token != "" && s.Token != refused && time.Now().Unix() < s.Expires {
			return nil
		}
		return err
	}
	a.mu.Lock()
	a.ses = n
	a.mu.Unlock()
	a.saveSession(n)
	return nil
}

func (a *app) start() {
	s, ok := a.loadSession()
	if !ok {
		needLogin()
		return
	}
	a.mu.Lock()
	a.ses = s
	a.mu.Unlock()
	a.connect(false)
}

func (a *app) loginBrowser() {
	cookies := browserLogins()
	if len(cookies) == 0 {
		emitErr("", "No Reddit login found in Firefox, Zen, LibreWolf, Floorp or Waterfox. Sign in at reddit.com there, or paste the cookie.")
		return
	}
	var last error
	for _, c := range cookies {
		if last = a.tryLogin(c); last == nil {
			return
		}
	}
	emitErr("", "%v", last)
}

func (a *app) loginCookie(text string) {
	c, ok := cleanCookie(text)
	if !ok {
		emitErr("", "That is not Reddit's cookie: it has no reddit_session")
		return
	}
	if err := a.tryLogin(c); err != nil {
		emitErr("", "%v", err)
	}
}

func (a *app) tryLogin(cookie string) error {
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	s, err := a.newToken(ctx, cookie)
	if err != nil {
		return err
	}
	a.mu.Lock()
	a.ses = s
	a.mu.Unlock()
	a.saveSession(s)
	a.connect(true)
	return nil
}

// logout forgets the login here. Reddit is not told: that would sign the
// browser out too.
func (a *app) logout() {
	a.stopSync()
	a.mu.Lock()
	a.ses = session{}
	a.reset()
	a.mu.Unlock()
	os.Remove(a.sessionPath())
	os.RemoveAll(filepath.Join(a.dir, "files"))
	auth("logged_out")
}

// browserLogins: the Reddit cookies of every Firefox-family browser profile
// (others encrypt theirs), the one used last first.
func browserLogins() []string {
	home, err := os.UserHomeDir()
	if err != nil {
		return nil
	}
	type login struct {
		cookie string
		used   int64
	}
	var all []login
	for _, root := range []string{".config/zen", ".zen", ".mozilla/firefox", ".config/mozilla/firefox", ".librewolf",
		".config/librewolf/librewolf", ".floorp", ".waterfox"} {
		found, _ := filepath.Glob(filepath.Join(home, root, "*", "cookies.sqlite"))
		for _, db := range found {
			if c, used, err := profileCookie(db); err != nil {
				logf("cookies of a browser profile: %v", err)
			} else if c != "" {
				all = append(all, login{c, used})
			}
		}
	}
	sort.Slice(all, func(i, j int) bool { return all[i].used > all[j].used })
	var out []string
	for _, l := range all {
		out = append(out, l.cookie)
	}
	return out
}

// profileCookie reads reddit.com's cookies from a copy: the browser keeps
// the file locked.
func profileCookie(path string) (cookie string, used int64, err error) {
	base := os.Getenv("XDG_RUNTIME_DIR")
	if st, err := os.Stat(base); err != nil || !st.IsDir() {
		base = ""
	}
	tmp, err := os.MkdirTemp(base, "underchat-cookies-")
	if err != nil {
		return "", 0, err
	}
	defer os.RemoveAll(tmp)
	for _, end := range []string{"", "-wal"} {
		b, err := os.ReadFile(path + end)
		if err != nil {
			if end == "" {
				return "", 0, err
			}
			continue
		}
		if err := os.WriteFile(filepath.Join(tmp, "cookies.sqlite"+end), b, 0o600); err != nil {
			return "", 0, err
		}
	}
	db, err := sql.Open("sqlite", "file:"+filepath.Join(tmp, "cookies.sqlite"))
	if err != nil {
		return "", 0, err
	}
	defer db.Close()
	rows, err := db.Query(`SELECT name, value, lastAccessed FROM moz_cookies WHERE host IN ('.reddit.com', 'reddit.com', 'www.reddit.com')
 AND originAttributes = ''`)
	if err != nil {
		return "", 0, err
	}
	defer rows.Close()
	var pairs []string
	for rows.Next() {
		var name, value string
		var at int64
		if err := rows.Scan(&name, &value, &at); err != nil {
			return "", 0, err
		}
		if name == "reddit_session" {
			used = at
		}
		pairs = append(pairs, name+"="+value)
	}
	c, ok := cleanCookie(strings.Join(pairs, "; "))
	if !ok {
		return "", 0, rows.Err()
	}
	return c, used, rows.Err()
}
