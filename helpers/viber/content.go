// What a message says, and the JSON ("MsgInfo") that Viber's apps write it
// in. Ported from Nova (MIT, see NOTICE).
package main

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"math"
	"net/url"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"unicode/utf16"
)

// Kinds of messages that every app knows.
const (
	mediaText       = 0
	mediaPhoto      = 1
	mediaOldVoice   = 2
	mediaVideo      = 3
	mediaSticker    = 4
	mediaLocation   = 5
	mediaAnimated   = 6
	mediaCard       = 7
	mediaLink       = 8
	mediaContact    = 9
	mediaFile       = 10
	mediaBotCard    = 12
	mediaOldRound   = 14
	clientRound     = 103
	clientVoice     = 104
	clientPoll      = 105
	clientEmoticon  = 107
	clientGIF       = 110
	flagPoll        = 1 << 6
	flagEveryone    = 1 << 18
	maxQuote        = 120
	everyoneMention = 12
)

// The server keeps files by the kind of message they belong to.
const (
	fileDocument = iota
	filePhoto
	fileVideo
	fileSpeex
)

type remoteFile struct {
	Object   int64  `json:"object,omitempty"`   // the sender knows it by this
	Download string `json:"download,omitempty"` // and everybody else by this
	Bucket   string `json:"bucket,omitempty"`
	Key      string `json:"key,omitempty"`
	ThumbKey string `json:"thumb_key,omitempty"`
	Name     string `json:"name,omitempty"`
	Size     int64  `json:"size,omitempty"`
	Kind     int    `json:"kind,omitempty"`
	Hash     string `json:"hash,omitempty"`
}

type quote struct {
	Token  int64  `json:"token"`
	Sender string `json:"sender,omitempty"` // "" = this account
	Media  int    `json:"media,omitempty"`
	Text   string `json:"text,omitempty"`
}

type mention struct {
	Start  int    `json:"start"` // in UTF-16 units
	End    int    `json:"end"`
	Member string `json:"member,omitempty"` // "" = everyone
}

type pollOption struct {
	Text  string `json:"text"`
	Token int64  `json:"token"` // of the hidden message that carries it: votes are reactions to that
}

// content is how a message is stored, too: only add fields.
type content struct {
	Kind      string       `json:"kind"` // text photo video round voice file gif sticker location contact poll event call unsupported unreadable
	Text      string       `json:"text,omitempty"`
	Mentions  []mention    `json:"mentions,omitempty"`
	File      *remoteFile  `json:"file,omitempty"`
	W         int          `json:"w,omitempty"`
	H         int          `json:"h,omitempty"`
	Ms        int64        `json:"ms,omitempty"` // how long it plays
	URL       string       `json:"url,omitempty"`
	Sticker   int64        `json:"sticker,omitempty"`
	Lat       float64      `json:"lat,omitempty"`
	Lon       float64      `json:"lon,omitempty"`
	Name      string       `json:"name,omitempty"`
	Phone     string       `json:"phone,omitempty"`
	Options   []pollOption `json:"options,omitempty"`
	Multiple  bool         `json:"multiple,omitempty"`
	Quote     *quote       `json:"quote,omitempty"`
	Forwarded bool         `json:"forwarded,omitempty"`
}

// action: what a received message does to its chat.
type action struct {
	what     string // new edit react option
	c        content
	token    int64 // the message meant by edit and react
	emoji    string
	mentions []mention
	text     string
	// this computer could not read it and got it again
	resent     int64
	resentTime int64
}

// token: apps write them as numbers, signed or not, sometimes in quotes.
type token int64

func (t *token) UnmarshalJSON(b []byte) error {
	s := strings.Trim(string(b), `"`)
	if n, err := strconv.ParseInt(s, 10, 64); err == nil {
		*t = token(n)
		return nil
	}
	n, err := strconv.ParseUint(s, 10, 64)
	*t = token(n)
	return err
}

// num: a number, which some apps put in quotes or write with a fraction.
type num float64

func (n *num) UnmarshalJSON(b []byte) error {
	s := strings.Trim(string(b), `"`)
	if s == "null" || s == "" {
		return nil
	}
	f, err := strconv.ParseFloat(s, 64)
	if err != nil || math.IsNaN(f) || math.Abs(f) > 1<<53 {
		return fmt.Errorf("not a number: %.20s", s)
	}
	*n = num(f)
	return nil
}

// words: a text, for which some apps write a number.
type words string

func (w *words) UnmarshalJSON(b []byte) error {
	var s string
	if json.Unmarshal(b, &s) == nil {
		*w = words(s)
		return nil
	}
	if len(b) > 0 && (b[0] == '{' || b[0] == '[') {
		return fmt.Errorf("not a text")
	}
	*w = words(b)
	return nil
}

type textRange struct {
	Start  num   `json:"start"`
	End    num   `json:"end"`
	Member words `json:"memberId"`
	Type   num   `json:"type"`
}

type cardItem struct {
	Text     words `json:"Text"`
	Columns  num   `json:"Columns"`
	Rows     num   `json:"Rows"`
	ImageURL words `json:"ImageUrl"`
	ThumbURL words `json:"ThumbnailUrl"`
	Image    words `json:"Image"`
	BgMedia  words `json:"BgMedia"`
	Body     words `json:"ActionBody"`
	Action   *struct {
		Parameters struct {
			URL words `json:"url"`
		} `json:"parameters"`
	} `json:"Action"`
}

type pollInfo struct {
	Type     words   `json:"type"`
	Tokens   []token `json:"tokens"`
	Multiple bool    `json:"multiple"`
	Quiz     words   `json:"quiz_text"`
	Options  []struct {
		Name  words `json:"name"`
		Token token `json:"token"`
		Quiz  words `json:"quiz_text"`
	} `json:"options"`
}

type fileInfo struct {
	Name     words `json:"FileName"`
	Ext      words `json:"FileExt"`
	Size     num   `json:"FileSize"`
	Hash     words `json:"FileHash"`
	Type     words `json:"ContentType"`
	Duration num   `json:"Duration"`
	Picture  *struct {
		Type words `json:"MediaType"`
		W    num   `json:"Width"`
		H    num   `json:"Height"`
	} `json:"mediaInfo"`
}

type msgInfo struct {
	quote *struct {
		Token  token `json:"token"`
		Type   num   `json:"type"`
		Member words `json:"memberID"`
		Text   words `json:"text"`
	}
	edit *struct {
		Token token `json:"token"`
	}
	reaction *struct {
		Old   *num   `json:"reaction"`
		Code  *num   `json:"reaction_v1"`
		Emoji *words `json:"reaction_v2"`
	}
	forward *struct {
		Label struct {
			On       bool `json:"forward_indication_enable"`
			Received bool `json:"incoming_message"`
		} `json:"current_forward_info"`
	}
	members, everyone []textRange
	resent            *struct {
		Token token `json:"token"`
		At    num   `json:"timestamp"`
	}
	poll  *pollInfo
	file  *fileInfo
	voice *struct {
		Ms num `json:"duration"`
	}
	round *struct{}
	enc   *struct {
		Key words `json:"EncParams"`
	}
	thumb *struct {
		Key words `json:"ThumbnailEP"`
	}
	custom *struct {
		Pack words `json:"package_id"`
		ID   num   `json:"sticker_id"`
	}
	bot *struct {
		Media words `json:"media"`
		Text  words `json:"text"`
		Thumb words `json:"thumbnail"`
		Alt   words `json:"alt_text"`
		Card  *struct {
			Items []cardItem `json:"Buttons"`
		} `json:"rich_media"`
	}
	typ, url, title, text, contentType, thumbURL, thumbType, source words
	address, name, phone, viberPhone                                words
	thumbW, thumbH                                                  num
}

// decodeInfo: a part that is not as expected counts as missing, so that it
// can't hide the rest of the message.
func decodeInfo(s string) msgInfo {
	var in msgInfo
	var parts map[string]json.RawMessage
	if json.Unmarshal([]byte(s), &parts) != nil {
		return in
	}
	take(parts, "quote", &in.quote)
	take(parts, "edit", &in.edit)
	take(parts, "1on1reactions", &in.reaction)
	take(parts, "generalFwdInfo", &in.forward)
	take(parts, "textMetaInfo", &in.members)
	take(parts, "textMetaInfo_v2", &in.everyone)
	take(parts, "encryptionRecoveryInfo", &in.resent)
	take(parts, "poll", &in.poll)
	take(parts, "fileInfo", &in.file)
	take(parts, "audio_ptt", &in.voice)
	take(parts, "ivmInfo", &in.round)
	take(parts, "MediaMetadata", &in.enc)
	take(parts, "ThumbnailInfo", &in.thumb)
	take(parts, "custom_sticker_info", &in.custom)
	take(parts, "pa_message_data", &in.bot)
	take(parts, "Type", &in.typ)
	take(parts, "URL", &in.url)
	take(parts, "Title", &in.title)
	take(parts, "Text", &in.text)
	take(parts, "ContentType", &in.contentType)
	take(parts, "ThumbnailURL", &in.thumbURL)
	take(parts, "ThumbnailContentType", &in.thumbType)
	take(parts, "ThumbnailWidth", &in.thumbW)
	take(parts, "ThumbnailHeight", &in.thumbH)
	take(parts, "ClientInnerMessageType", &in.source)
	take(parts, "Address", &in.address)
	take(parts, "Name", &in.name)
	take(parts, "PhoneNumber", &in.phone)
	take(parts, "ViberNumber", &in.viberPhone)
	return in
}

func take[T any](parts map[string]json.RawMessage, name string, to *T) {
	raw, ok := parts[name]
	if !ok || string(raw) == "null" {
		return
	}
	var v T
	if json.Unmarshal(raw, &v) == nil {
		*to = v
	}
}

//go:embed shortcodes.txt
var shortcodeList string

var (
	shortcodes = sync.OnceValue(func() map[string]string {
		out := map[string]string{}
		for l := range strings.Lines(shortcodeList) {
			if word, emoji, ok := strings.Cut(strings.TrimSpace(l), " "); ok {
				out[word] = emoji
			}
		}
		return out
	})
	shortcode = regexp.MustCompile(`\((\S{1,20}?)\)`)
)

func units(s string) int { return len(utf16.Encode([]rune(s))) }

// unshort writes "(smiley)" as the emoji Viber means by it, and moves the
// mentions along with the text around them.
func unshort(s string, ms []mention) (string, []mention) {
	var out strings.Builder
	at := 0
	type shift struct{ end, by int }
	var shifts []shift
	for _, m := range shortcode.FindAllStringSubmatchIndex(s, -1) {
		emoji, ok := shortcodes()[s[m[2]:m[3]]]
		if !ok {
			continue
		}
		out.WriteString(s[at:m[0]])
		out.WriteString(emoji)
		at = m[1]
		if len(ms) > 0 {
			shifts = append(shifts, shift{units(s[:m[1]]), units(s[m[0]:m[1]]) - units(emoji)})
		}
	}
	if at == 0 {
		return s, ms
	}
	out.WriteString(s[at:])
	moved := func(p int) int {
		by := 0
		for _, x := range shifts {
			if x.end <= p {
				by += x.by
			}
		}
		return p - by
	}
	ms = slices.Clone(ms)
	for i := range ms {
		ms[i].Start, ms[i].End = moved(ms[i].Start), moved(ms[i].End)
	}
	return out.String(), ms
}

// decodeMessage makes sense of a received message. Apps of every age are
// around, so nothing here fails.
func decodeMessage(w *wire) action {
	in := decodeInfo(w.info)
	a := decodeAction(w, in)
	if in.resent != nil {
		a.resent, a.resentTime = int64(in.resent.Token), int64(in.resent.At)
	}
	return a
}

func decodeAction(w *wire, in msgInfo) action {
	var ms []mention
	most := units(w.text)
	for _, r := range append(in.members, in.everyone...) {
		if r.Start < 0 || int(r.End) > most || r.Start >= r.End {
			continue
		}
		switch {
		case r.Type == 0 && r.Member != "":
			ms = append(ms, mention{int(r.Start), int(r.End), string(r.Member)})
		case r.Type == everyoneMention:
			ms = append(ms, mention{int(r.Start), int(r.End), ""})
		}
	}
	text, ms := unshort(w.text, ms)
	switch {
	case in.edit != nil:
		return action{what: "edit", token: int64(in.edit.Token), text: text, mentions: ms}
	case in.reaction != nil && in.quote != nil:
		code := 1
		if in.reaction.Old != nil {
			code = int(*in.reaction.Old)
		}
		if in.reaction.Code != nil {
			code = int(*in.reaction.Code)
		}
		own := ""
		if in.reaction.Emoji != nil {
			own = string(*in.reaction.Emoji)
		}
		return action{what: "react", token: int64(in.quote.Token), emoji: reactionEmoji(code, own)}
	case in.poll != nil && in.poll.Type == "option":
		return action{what: "option", text: first(string(in.poll.Quiz), w.text)}
	}
	c := decodeContent(w, in, text)
	if c.Kind == "text" && c.Mentions == nil {
		c.Mentions = ms
	}
	if q := in.quote; q != nil {
		t, _ := unshort(string(q.Text), nil)
		if q.Type != mediaText {
			t = "" // only a description, or JSON
		}
		c.Quote = &quote{int64(q.Token), string(q.Member), int(q.Type), t}
	}
	c.Forwarded = in.forward != nil && in.forward.Label.On && in.forward.Label.Received
	return action{what: "new", c: c}
}

func decodeContent(w *wire, in msgInfo, text string) content {
	isFile := slices.Contains([]int{mediaPhoto, mediaOldVoice, mediaVideo, mediaFile, mediaOldRound}, w.media)
	unsupported := content{Kind: "unsupported", Text: text}
	switch {
	case in.poll != nil && in.poll.Type == "poll":
		return decodePoll(in.poll, text)
	case in.custom != nil:
		return content{Kind: "sticker", URL: first(string(in.url), string(in.thumbURL))}
	case in.bot != nil:
		var items []cardItem
		if in.bot.Card != nil {
			items = in.bot.Card.Items
		}
		lines := []string{strings.TrimSpace(string(in.bot.Text))}
		link := ""
		for _, i := range items {
			lines = append(lines, i.lines()...)
			link = first(link, i.url())
		}
		link = first(link, webURL(string(in.bot.Media)))
		return decodeLines(lines, link, first(text))
	case in.file != nil || isFile:
		return decodeFile(w, in, text)
	}
	switch w.media {
	case mediaText:
		return content{Kind: "text", Text: text}
	case mediaSticker, mediaAnimated:
		id := w.object
		if id <= 0 {
			id, _ = strconv.ParseInt(w.download, 16, 64)
		}
		if id <= 0 {
			return unsupported
		}
		return content{Kind: "sticker", Sticker: id}
	case mediaLocation:
		return content{Kind: "location", Lat: float64(w.lat) / 1e7, Lon: float64(w.lon) / 1e7, Text: first(string(in.address), string(in.title))}
	case mediaLink, mediaCard, mediaBotCard:
		if items := cardItems(w.text); items != nil {
			var lines []string
			link := ""
			for _, i := range items {
				lines = append(lines, i.lines()...)
				link = first(link, i.url())
			}
			return decodeLines(lines, link, "")
		}
		link := webURL(string(in.url))
		if link == "" {
			return content{Kind: "text", Text: text}
		}
		if w.clientMedia == clientGIF || in.contentType == "image/gif" || in.thumbType == "image/gif" ||
			strings.EqualFold(string(in.source), "expressionPanelGif") || strings.EqualFold(string(in.typ), "gif") {
			return content{Kind: "gif", URL: link, W: int(in.thumbW), H: int(in.thumbH)}
		}
		return decodeLines([]string{first(strings.TrimSpace(string(in.text)), strings.TrimSpace(text)), strings.TrimSpace(string(in.title))}, link, "")
	case mediaContact:
		phone, name := first(strings.TrimSpace(string(in.phone)), string(in.viberPhone)), string(in.name)
		if phone == "" && name == "" {
			return unsupported
		}
		return content{Kind: "contact", Name: name, Phone: phone}
	}
	return unsupported
}

// decodeLines: a card (a link with its preview, what a bot says) as text.
func decodeLines(lines []string, link, otherwise string) content {
	var out []string
	for _, l := range lines {
		if l != "" && !slices.Contains(out, l) {
			out = append(out, l)
		}
	}
	if len(out) == 0 && otherwise != "" {
		out = []string{otherwise}
	}
	if link != "" && !slices.ContainsFunc(out, func(l string) bool { return strings.Contains(l, link) }) {
		out = append(out, link)
	}
	if len(out) == 0 {
		return content{Kind: "unsupported"}
	}
	return content{Kind: "text", Text: strings.Join(out, "\n")}
}

func decodePoll(p *pollInfo, text string) content {
	c := content{Kind: "poll", Text: first(string(p.Quiz), text), Multiple: p.Multiple}
	for i := range max(len(p.Options), len(p.Tokens)) {
		var o pollOption
		if i < len(p.Options) {
			o = pollOption{first(string(p.Options[i].Quiz), string(p.Options[i].Name)), int64(p.Options[i].Token)}
		}
		if o.Token == 0 && i < len(p.Tokens) {
			o.Token = int64(p.Tokens[i])
		}
		c.Options = append(c.Options, o)
	}
	return c
}

func decodeFile(w *wire, in msgInfo, text string) content {
	f := &remoteFile{Object: w.object, Download: w.download, Bucket: w.bucket}
	key := w.key
	if key == nil && in.enc != nil {
		key = decodeMediaKey(string(in.enc.Key))
	}
	if key.usable() {
		f.Key = key.encode()
	}
	if in.thumb != nil && decodeMediaKey(string(in.thumb.Key)) != nil {
		f.ThumbKey = string(in.thumb.Key)
	}
	f.Kind = map[int]int{mediaPhoto: filePhoto, mediaVideo: fileVideo, mediaOldVoice: fileSpeex}[w.media]
	c := content{File: f}
	var typ, ext, pic string
	seconds := float64(0)
	if i := in.file; i != nil {
		f.Name, f.Size, f.Hash = string(i.Name), int64(i.Size), string(i.Hash)
		typ, ext, seconds = strings.ToUpper(string(i.Type)), string(i.Ext), float64(i.Duration)
		if i.Picture != nil {
			pic, c.W, c.H = strings.ToLower(string(i.Picture.Type)), int(i.Picture.W), int(i.Picture.H)
		}
	}
	long := int64(w.duration)
	if long == 0 {
		long = int64(seconds)
	}
	switch {
	case in.round != nil || w.clientMedia == clientRound || w.media == mediaOldRound || ext == "vptt":
		c.Kind, c.Ms = "round", long
	case in.voice != nil || w.media == mediaOldVoice || typ == "AUDIO":
		// in seconds or ms, by who sent it, unless it says exactly
		if long < 1000 {
			long *= 1000
		}
		if in.voice != nil && in.voice.Ms > 0 {
			long = int64(in.voice.Ms)
		}
		c.Kind, c.Ms = "voice", long
	case pic == "gif" || w.clientMedia == clientGIF:
		c.Kind = "gif"
	case w.media == mediaPhoto:
		c.Kind, c.Text = "photo", text
	case w.media == mediaVideo:
		c.Kind, c.Text, c.Ms = "video", text, long
	case w.media == mediaFile:
		c.Kind = "file"
	default:
		return content{Kind: "unsupported", Text: text}
	}
	return c
}

func webURL(s string) string {
	s = strings.TrimSpace(s)
	if l := strings.ToLower(s); strings.HasPrefix(l, "https://") || strings.HasPrefix(l, "http://") {
		return s
	}
	return ""
}

var (
	lineBreak = regexp.MustCompile(`(?i)<br\s*/?>|</p>|</div>`)
	htmlTag   = regexp.MustCompile(`<[^>]*>`)
	unescape  = strings.NewReplacer("&nbsp;", " ", "&lt;", "<", "&gt;", ">", "&quot;", `"`, "&#39;", "'", "&amp;", "&")
)

func (i cardItem) lines() (out []string) {
	s := unescape.Replace(htmlTag.ReplaceAllString(lineBreak.ReplaceAllString(string(i.Text), "\n"), ""))
	for _, l := range strings.Split(s, "\n") {
		if l = strings.TrimSpace(l); l != "" {
			out = append(out, l)
		}
	}
	return out
}

func (i cardItem) url() string {
	if i.Action != nil {
		if u := webURL(string(i.Action.Parameters.URL)); u != "" {
			return u
		}
	}
	return webURL(string(i.Body))
}

// cardItems: the cells of a card, which its text holds as a JSON array.
func cardItems(s string) (out []cardItem) {
	var raw []json.RawMessage
	if !strings.HasPrefix(strings.TrimSpace(s), "[") || json.Unmarshal([]byte(s), &raw) != nil {
		return nil
	}
	for _, r := range raw {
		var i cardItem
		if json.Unmarshal(r, &i) == nil {
			out = append(out, i)
		}
	}
	return out
}

type obj = map[string]any

func toJSON(v any) string {
	b, err := json.Marshal(v)
	if err != nil {
		panic(err) // never: only texts and numbers
	}
	return string(b)
}

// encoder writes what this account says, as Viber's apps understand it.
type encoder struct{ own string }

func (e encoder) quoted(q *quote) obj {
	text := []rune(q.Text)
	if len(text) > maxQuote {
		text = text[:maxQuote]
	}
	return obj{"token": q.Token, "type": q.Media, "memberID": first(q.Sender, e.own), "text": string(text), "messageID": 0, "replySource": 0}
}

func withMentions(info obj, ms []mention) {
	var members, everyone []obj
	for _, m := range ms {
		if m.Member == "" {
			everyone = append(everyone, obj{"start": m.Start, "end": m.End, "type": everyoneMention})
		} else {
			members = append(members, obj{"start": m.Start, "end": m.End, "memberId": m.Member, "type": 0})
		}
	}
	if members != nil {
		info["textMetaInfo"] = members
	}
	if everyone != nil {
		info["textMetaInfo_v2"] = everyone
	}
}

// message: again is the token and time of the message when it is sent again
// to someone who could not read it.
func (e encoder) message(c content, thumb []byte, again, againTime int64) (*wire, error) {
	w, info := &wire{thumb: thumb}, obj{}
	switch c.Kind {
	case "text":
		w.text = c.Text
		withMentions(info, c.Mentions)
		for _, m := range c.Mentions {
			if m.Member == "" {
				w.extraFlags |= flagEveryone
			} else if !slices.Contains(w.mentioned, m.Member) {
				w.mentioned = append(w.mentioned, m.Member)
			}
		}
	case "photo":
		w.media, w.clientMedia, w.text = mediaPhoto, 1, c.Text
		e.file(w, info, c, "PIC", "image.jpg", obj{"MediaType": "image", "Width": c.W, "Height": c.H, "isSendImageInHd": false}, 0)
	case "video":
		w.media, w.clientMedia, w.text = mediaVideo, 3, c.Text
		e.file(w, info, c, "VIDEO", "video.mp4", obj{"MediaType": "video", "Width": c.W, "Height": c.H}, c.Ms)
	case "gif":
		w.media, w.clientMedia = mediaFile, clientGIF
		e.file(w, info, c, "FILE", "image.gif", obj{"MediaType": "GIF", "Width": c.W, "Height": c.H}, 0)
	case "file":
		w.media, w.clientMedia = mediaFile, 10
		e.file(w, info, c, "FILE", "file", nil, 0)
	case "poll":
		var tokens []int64
		var options []obj
		for _, o := range c.Options {
			tokens = append(tokens, o.Token)
			options = append(options, obj{"name": o.Text, "token": o.Token})
		}
		w.clientMedia, w.text, w.extraFlags = clientPoll, c.Text, flagPoll
		info["poll"] = obj{"type": "poll", "tokens": tokens, "multiple": c.Multiple, "groupID": "", "senderID": e.own, "mode": 0, "options": options}
	default:
		return nil, fmt.Errorf("a %s can't be sent", c.Kind)
	}
	extra, parent := obj{"reply_identifier": 0}, obj{}
	if c.Quote != nil {
		info["quote"] = e.quoted(c.Quote)
		extra = obj{"reply_identifier": 1, "reply_parent_token": c.Quote.Token}
		parent["original_token"] = c.Quote.Token
		w.repliedMember = first(c.Quote.Sender, e.own)
	}
	if again != 0 {
		info["encryptionRecoveryInfo"] = obj{"token": again, "timestamp": againTime}
	}
	w.info, w.messageExtra = toJSON(info), toJSON(extra)
	if len(parent) > 0 {
		w.mediaExtra = toJSON(parent)
	}
	return w, nil
}

func (e encoder) file(w *wire, info obj, c content, typ, name string, picture obj, ms int64) {
	f := c.File
	if f == nil {
		f = &remoteFile{}
	}
	name = first(f.Name, name)
	ext := "/"
	if i := strings.LastIndexByte(name, '.'); i >= 0 {
		ext = name[i+1:]
	}
	about := obj{"FileName": name, "FileExt": ext, "FileSize": f.Size, "OrigSize": f.Size, "FileHash": f.Hash, "ContentType": typ}
	if ms > 0 {
		about["Duration"] = ms
	}
	if picture != nil {
		about["mediaInfo"] = picture
	}
	info["fileInfo"] = about
	w.object, w.download, w.bucket, w.duration = f.Object, f.Download, f.Bucket, uint32(ms)
	if w.key = decodeMediaKey(f.Key); w.key != nil {
		info["MediaMetadata"] = obj{"EncParams": f.Key}
	}
	if f.ThumbKey != "" {
		info["ThumbnailInfo"] = obj{"ThumbnailEP": f.ThumbKey}
	}
}

func (e encoder) edit(message int64, text string, ms []mention) *wire {
	info := obj{"edit": obj{"token": message, "messageId": 0, "isSilent": false}}
	withMentions(info, ms)
	return &wire{text: text, info: toJSON(info), messageExtra: toJSON(obj{"reply_identifier": 0})}
}

// What apps that know no reactions show in their place.
var reactionWords = []string{"(purple_heart)", "(laugh)", "(oh)", "(sad)", "(angry)", "(like)"}

// reaction: one in a direct chat. (In groups there is reactionFrame.)
func (e encoder) reaction(to *quote, emoji, before string) *wire {
	code := reactionCode(emoji)
	r := obj{"reaction": 1, "reaction_v1": code}
	if code <= 5 { // apps from before the thumbs-up know no more
		r["reaction"] = code
	}
	prev := obj{"prev_reaction_type": reactionCode(before)}
	if before != "" {
		prev["prev_reaction_text"] = before
	}
	text := emoji
	if code == 7 {
		r["reaction_v2"] = emoji
	} else if code > 0 {
		text = reactionWords[code-1]
	}
	return &wire{
		clientMedia: clientEmoticon, text: text,
		info: toJSON(obj{"quote": e.quoted(to), "1on1reactions": r,
			"backwardCompatibility": obj{"features": []int{1}, "flags": 3}, "reaction_synced_info": prev}),
		mediaExtra:   toJSON(obj{"original_token": to.Token}),
		messageExtra: toJSON(obj{"reply_identifier": 1, "reply_parent_token": to.Token}),
	}
}

// mediaOf: the number of a kind of message, for what quotes it.
func mediaOf(c content) int {
	return map[string]int{"photo": mediaPhoto, "video": mediaVideo, "round": mediaVideo, "voice": mediaFile, "file": mediaFile,
		"gif": mediaFile, "sticker": mediaSticker, "location": mediaLocation, "contact": mediaContact}[c.Kind]
}

func stickerURL(id int64) string {
	return fmt.Sprintf("https://content.cdn.viber.com/stickers/130/%d/%08d.png", id/100*100, id)
}

// gifHost: whether a picture from there is fetched. Anybody can write any
// address into a message, and who runs that would learn when it is read and
// from where; so only the ones Viber's own GIF picker uses.
func gifHost(s string) bool {
	u, err := url.Parse(s)
	if err != nil || u.Scheme != "https" || u.Port() != "" {
		return false
	}
	for _, h := range []string{"giphy.com", "tenor.com", "viber.com"} {
		if u.Hostname() == h || strings.HasSuffix(u.Hostname(), "."+h) {
			return true
		}
	}
	return false
}
