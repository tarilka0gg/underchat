// Linking this computer to the phone's account with a QR code. The phone
// stays signed in, and both get all messages from then on.
// Ported from Nova (MIT, see NOTICE).
package main

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/rand"
	"encoding/base64"
	"encoding/hex"
	"encoding/xml"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

const activationURL = "https://activations-dtp.viber.com/viber/viber.php"

var (
	errCodeEnded = errors.New("nobody scanned the code in time")
	errNoLink    = errors.New("the phone could not link this computer")
)

// account: what linking gives, and what is kept of it.
type account struct {
	UDID       []byte `json:"udid"`
	Key        []byte `json:"key"`
	Member     string `json:"member"`
	Identity   []byte `json:"identity"` // private, the same on all devices of the account
	Fallback   []byte `json:"fallback"`
	FallbackR  []byte `json:"fallback_ratchet"`
	Phone      string `json:"phone"`
	preKeys    []preKey
	loginsUsed int64
}

type linker struct {
	http    *http.Client
	url     string
	servers []string
	name    string
	pause   time.Duration // before trying again
	logins  int64
	preKeys []preKey
	// fallback: used when the server has run out of the others
	fallback preKey
}

func newLinker(client *http.Client) *linker {
	return &linker{http: noRedirects(client), url: activationURL, servers: servers, name: "underchat", pause: 2 * time.Second, fallback: newPreKey()}
}

func noRedirects(c *http.Client) *http.Client {
	n := *c
	n.CheckRedirect = func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }
	return &n
}

// link returns once the phone has scanned the code given to show.
func (l *linker) link(ctx context.Context, show func(code string), scanned func()) (*account, error) {
	udid, life, err := l.announce(ctx)
	if err != nil {
		return nil, err
	}
	key := newPair()
	ok, err := l.approval(ctx, udid, life, func() { show(linkingCode(udid, key)) })
	if err != nil {
		return nil, err
	}
	scanned()
	code, err := ok.code(key)
	if err != nil {
		return nil, err
	}
	cred, err := l.activate(ctx, udid, ok, code)
	if err != nil {
		return nil, err
	}
	identity, err := l.identity(ctx, cred, key)
	if err != nil {
		return nil, err
	}
	a := &account{UDID: udid, Key: cred.key, Member: cred.member, Identity: identity.private,
		Fallback: l.fallback.key.private, FallbackR: l.fallback.ratchet.private, preKeys: l.preKeys, loginsUsed: l.logins}
	if ok.phone != "" {
		a.Phone = "+" + ok.calling + ok.phone
	}
	return a, nil
}

func linkingCode(udid []byte, key keyPair) string {
	k := strings.ReplaceAll(base64.URLEncoding.EncodeToString(key.public), "=", ".")
	return "viber://auth?u=" + hex.EncodeToString(udid) + "&k=" + k + "&r=1&v=2"
}

// announce tells the server of this computer, under a new id.
func (l *linker) announce(ctx context.Context) ([]byte, time.Duration, error) {
	for range 3 {
		udid := random(20)
		r, err := l.post(ctx, "SecondaryPreRegister", "UDID", hex.EncodeToString(udid), "PushToken", "", "DeviceType", l.model(),
			"SystemVersion", osVersion, "System", "Linux", "ViberVersion", appVersion, "Language", "en")
		if err != nil {
			return nil, 0, err
		}
		switch r.text("Status") {
		case "1":
			secs, err := strconv.Atoi(r.text("QRCodeTTL"))
			if err != nil {
				secs = 600
			}
			return udid, time.Duration(min(max(secs, 60), 900)) * time.Second, nil
		case "119": // the id is taken
		default:
			return nil, 0, r.refusal()
		}
	}
	return nil, 0, errors.New("Viber takes no id for this computer")
}

func (l *linker) model() string { return l.name + " Linux (x86_64)" }

// approved: the phone has scanned the code.
type approved struct {
	token          int64
	sealedCode     []byte
	plain          string
	phone, calling string
}

const (
	codeNonce     = 0x4533544b5a575468 // "hTWZKT3E"
	identityNonce = 0x343778324c396841 // "Ah9L2x74"
)

func readApproved(body []byte) (approved, error) {
	r := reader{b: body}
	r.skip(20)
	a := approved{token: r.i64(), sealedCode: r.bytes()}
	a.plain = r.strOr()
	r.strOr() // the whole number
	a.calling = strings.TrimPrefix(r.strOr(), "+")
	a.phone = r.strOr()
	return a, r.err
}

func (a approved) code(key keyPair) (string, error) {
	if s := strings.TrimSpace(a.plain); s != "" {
		return s, nil
	}
	b, err := unseal(key, a.sealedCode, codeNonce)
	return strings.Trim(string(b), "\x00 "), err
}

// unseal opens what was encrypted for key with a one-time key: that one's
// public half, the text, its proof.
func unseal(key keyPair, b []byte, nonce uint64) ([]byte, error) {
	if len(b) < 64 {
		return nil, errDecrypt
	}
	shared, err := key.agree(b[:32])
	if err != nil {
		return nil, err
	}
	secret, text := hash(shared), b[32:len(b)-32]
	if !hmac.Equal(mac(secret, text), b[len(b)-32:]) {
		return nil, errDecrypt
	}
	return salsaXOR(secret, nonce, text), nil
}

func (l *linker) approval(ctx context.Context, udid []byte, life time.Duration, ready func()) (approved, error) {
	var out approved
	shown := false
	retry := func(err error) bool {
		var no *refused
		return shown && !errors.As(err, &no) && !errors.Is(err, errNoLink)
	}
	up := func() {
		if !shown {
			ready()
		}
		shown = true
	}
	err := l.wait(ctx, unlinked(udid), life, 0x18, 3, retry, up, func(c *conn, f frame) (bool, error) {
		switch f.kind {
		case 296:
			var err error
			if out, err = readApproved(f.body); err != nil {
				return false, err
			}
			return true, c.send(newFrame(297, func(w *writer) { w.i64(out.token) }))
		case 722:
			r := reader{b: f.body}
			token := r.i64()
			_ = c.send(newFrame(723, func(w *writer) { w.i64(token) }))
			return false, errNoLink
		}
		return false, nil
	})
	if errors.Is(err, context.DeadlineExceeded) {
		err = errCodeEnded
	}
	return out, err
}

func (l *linker) activate(ctx context.Context, udid []byte, ok approved, code string) (credentials, error) {
	id := hex.EncodeToString(udid)
	r, err := l.post(ctx, "RegisterUser", "PhoneNumber", ok.phone, "PushToken", "", "CountryIDDCode", ok.calling, "UDID", id,
		"DeviceType", l.model(), "SystemVersion", osVersion, "System", "Linux", "ViberVersion", appVersion, "SecondaryDevice", "1",
		"Language", "en", "SecureMessaging", "1", "SixDigitsCode", "1", "SecondaryPreReg", "1")
	if err == nil && r.text("Status") != "1" {
		err = r.refusal()
	}
	if err != nil {
		return credentials{}, err
	}
	r, err = l.post(ctx, "ActivateUser", "UDID", id, "ActivationCode", code, "ProtocolVersion", "51", "Language", "en", "System", "Linux")
	if err == nil && r.text("Status") != "1" {
		err = r.refusal()
	}
	if err != nil {
		return credentials{}, err
	}
	member := r.text("MID")
	if member == "" {
		member = r.text("mid")
	}
	key, err := hex.DecodeString(r.text("DeviceKey"))
	if err != nil || len(key) != 32 || member == "" {
		return credentials{}, errors.New("Viber linked this computer but sent no keys")
	}
	return credentials{udid, key, member}, nil
}

// identity: the phone sends the account's key once this computer has logged
// in.
func (l *linker) identity(ctx context.Context, cred credentials, key keyPair) (keyPair, error) {
	var out keyPair
	refusals := 0
	retry := func(err error) bool {
		var no *refused
		if errors.As(err, &no) {
			// the account may take a moment to know its new device
			refusals++
			return refusals <= 5
		}
		return !errors.Is(err, errDecrypt)
	}
	err := l.wait(ctx, cred, 90*time.Second, 0x10, 0, retry, func() {}, func(c *conn, f frame) (bool, error) {
		switch f.kind {
		case msgSharedIdentity:
			r := reader{b: f.body}
			r.skip(20)
			token := r.i64()
			b, err := unseal(key, r.bytes(), identityNonce)
			if err != nil {
				return false, err
			}
			if out, err = pairOf(b); err != nil {
				return false, err
			}
			return true, c.send(sharedIdentityAck(token))
		case msgStockRequest:
			token, n, err := readStockRequest(f.body)
			if err != nil {
				return false, err
			}
			fresh := make([]preKey, n)
			for i := range fresh {
				fresh[i] = newPreKey()
			}
			l.preKeys = append(l.preKeys, fresh...)
			return false, c.send(stockFrame(token, fresh))
		}
		return false, nil // not confirmed: the server says it again after the next login
	})
	if errors.Is(err, context.DeadlineExceeded) {
		err = errors.New("the phone has not sent the account's key: open Viber on it and try again")
	}
	return out, err
}

// wait stays connected until read has what it waits for.
func (l *linker) wait(ctx context.Context, cred credentials, most time.Duration, flags, mode int, retry func(error) bool,
	up func(), read func(*conn, frame) (bool, error)) error {
	ctx, cancel := context.WithTimeout(ctx, most)
	defer cancel()
	for {
		done, err := l.session(ctx, cred, flags, mode, up, read)
		if done {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if !retry(err) {
			return err
		}
		logf("linking: %v", err)
		select {
		case <-time.After(l.pause):
		case <-ctx.Done():
			return ctx.Err()
		}
	}
}

func (l *linker) session(ctx context.Context, cred credentials, flags, mode int, up func(), read func(*conn, frame) (bool, error)) (bool, error) {
	server := l.servers[int(l.logins)%len(l.servers)]
	l.logins++
	c, err := dial(ctx, server, cred, newProfile(l.name, make([]byte, 32), l.fallback), l.logins, 1)
	if err != nil {
		return false, err
	}
	defer c.net.Close()
	defer context.AfterFunc(ctx, func() { c.net.Close() })()
	up()
	stop := make(chan struct{})
	defer close(stop)
	go func() {
		t := time.NewTicker(time.Minute)
		defer t.Stop()
		for c.send(aliveFrame(flags, 0, mode)) == nil {
			select {
			case <-t.C:
			case <-stop:
				return
			}
		}
	}()
	for {
		f, err := c.next()
		if err != nil {
			return false, err
		}
		if done, err := read(c, f); done || err != nil {
			return done && err == nil, err
		}
	}
}

// reply: an answer of the servers that let devices in.
type reply struct {
	XMLName xml.Name
	Items   []struct {
		XMLName xml.Name
		Text    string `xml:",chardata"`
	} `xml:",any"`
}

func (r *reply) text(name string) string {
	for _, i := range r.Items {
		if i.XMLName.Local == name {
			return strings.TrimSpace(i.Text)
		}
	}
	return ""
}

func (r *reply) refusal() error {
	why := r.text("ErrorMessage")
	if why == "" {
		why = r.text("Message")
	}
	return fmt.Errorf("Viber refused to link this computer (%s) %s", r.text("Status"), why)
}

func (l *linker) post(ctx context.Context, function string, fields ...string) (*reply, error) {
	doc := bytes.NewBufferString("XMLDOC=<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<" + function + "Request>\n")
	for i := 0; i < len(fields); i += 2 {
		fmt.Fprintf(doc, "    <%s>%s</%s>\n", fields[i], fields[i+1], fields[i])
	}
	doc.WriteString("</" + function + "Request>\n")
	at := l.url + "?function=" + function
	for range 10 {
		req, err := http.NewRequestWithContext(ctx, "POST", at, bytes.NewReader(doc.Bytes()))
		if err != nil {
			return nil, err
		}
		for k, v := range map[string]string{
			"Content-Type": "application/x-www-form-urlencoded",
			"User-Agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) " +
				"QtWebEngine/6.10.2 Chrome/134.0.0.0 Safari/537.36",
			"x-client-type": "linux", "x-client-os": "Linux_Arch Linux", "x-client-version": appVersion,
			"x-client-device": "desktop", "x-request-id": newUUID(), "Accept-Language": "en-US,*",
		} {
			req.Header.Set(k, v)
		}
		resp, err := l.http.Do(req)
		if err != nil {
			return nil, err
		}
		b, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
		resp.Body.Close()
		if err != nil {
			return nil, err
		}
		if to := resp.Header.Get("Location"); resp.StatusCode/100 == 3 && to != "" {
			next, err := resp.Request.URL.Parse(to)
			if err != nil || !viberHost(next) {
				return nil, errors.New("sent away from Viber's servers")
			}
			at = next.String()
			continue
		}
		if resp.StatusCode != http.StatusOK {
			return nil, fmt.Errorf("Viber's server answers %s", resp.Status)
		}
		out := &reply{}
		if err := xml.Unmarshal(bytes.TrimSpace(bytes.TrimPrefix(b, []byte("\uFEFF"))), out); err != nil {
			return nil, fmt.Errorf("Viber's server answers something unreadable: %w", err)
		}
		if out.XMLName.Local != function+"Response" {
			return nil, fmt.Errorf("Viber's server answers with %s", out.XMLName.Local)
		}
		logf("linking: %s: %s", function, out.text("Status"))
		return out, nil
	}
	return nil, errors.New("sent from server to server too many times")
}

func viberHost(u *url.URL) bool {
	h := u.Hostname()
	return u.Scheme == "https" && (h == "viber.com" || strings.HasSuffix(h, ".viber.com"))
}

func newUUID() string {
	var b [16]byte
	_, _ = rand.Read(b[:])
	b[6], b[8] = b[6]&0x0f|0x40, b[8]&0x3f|0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[:4], b[4:6], b[6:8], b[8:10], b[10:])
}
