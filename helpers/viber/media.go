// The files of messages: encrypted here, kept by Viber's media server.
// The server's side was ported from Nova (MIT, see NOTICE).
package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"
)

// The server refuses larger files.
const maxFile = 200 << 20

type mediaServer struct {
	http     *http.Client
	up, down string
	udid     []byte
	ask      func(ctx context.Context) (pass string, end time.Time, err error)

	mu   sync.Mutex
	pass string
	end  time.Time
}

func newMediaServer(udid []byte) *mediaServer {
	return &mediaServer{http: noRedirects(&http.Client{}), up: "https://media.api.viber.com/api/v2", down: "https://media.cdn.viber.com", udid: udid}
}

// token gives the pass for the server, but not the one it refused.
func (m *mediaServer) token(ctx context.Context, refused string) (string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.pass != "" && m.pass != refused && time.Until(m.end) > time.Minute {
		return m.pass, nil
	}
	pass, end, err := m.ask(ctx)
	if err == nil && pass == "" {
		err = errors.New("Viber gives no pass for its media server")
	}
	if err != nil {
		return "", err
	}
	m.pass, m.end = pass, end
	return pass, nil
}

// url: Encode sorts by name, which the server insists on.
func (m *mediaServer) url(base, path string, more url.Values) string {
	more.Set("rqvr", "1")
	more.Set("udid", hex.EncodeToString(m.udid))
	more.Set("sdcc", "0")
	more.Set("vcpv", "51")
	more.Set("styp", "1")                     // as a phone: computers are refused large photos
	more.Set("xuav", phoneVersion+"-0000000") // one that goes with it: any other is refused
	more.Set("xuat", fmt.Sprintf("%08x", time.Now().Unix())+hex.EncodeToString(random(4)))
	return base + "/media/" + path + "?" + more.Encode()
}

func describe(kind int, community bool) url.Values {
	v := url.Values{}
	if t := map[int]string{filePhoto: "jpg", fileVideo: "mp4", fileSpeex: "speex"}[kind]; t != "" {
		v.Set("fltp", t)
	}
	if community || kind == fileDocument {
		v.Set("ispg", strconv.FormatBool(community))
	}
	return v
}

func filePath(kind int) string {
	switch kind {
	case filePhoto, fileVideo:
		return "share_file"
	case fileSpeex:
		return "audio_file"
	}
	return "generic_file"
}

// call asks Viber's own server, once more with a new pass if it does not
// like this one.
func (m *mediaServer) call(ctx context.Context, method, at string) (*http.Response, error) {
	refused := ""
	for {
		pass, err := m.token(ctx, refused)
		if err != nil {
			return nil, err
		}
		req, err := http.NewRequestWithContext(ctx, method, at, nil)
		if err != nil {
			return nil, err
		}
		for k, v := range map[string]string{"Authorization": "Bearer " + pass, "x-client-type": "linux", "x-client-os": "Linux_" + osVersion,
			"x-client-version": appVersion, "x-request-id": newUUID()} {
			req.Header.Set(k, v)
		}
		resp, err := m.http.Do(req)
		if err != nil {
			return nil, err
		}
		if resp.StatusCode == http.StatusUnauthorized && refused == "" {
			resp.Body.Close()
			refused = pass
			continue
		}
		return resp, nil
	}
}

type uploadTarget struct {
	Method string
	URL    string `json:"Url"`
	Signed map[string]json.RawMessage
}

// headers: their signature is part of the address, so exactly these.
func (u *uploadTarget) headers() http.Header {
	h := http.Header{}
	set := func(all map[string]json.RawMessage) {
		for k, v := range all {
			var s string
			if json.Unmarshal(v, &s) == nil {
				h.Set(k, s)
			} else if len(v) > 0 && v[0] != '{' && v[0] != '[' && string(v) != "null" {
				h.Set(k, string(v))
			}
		}
	}
	set(u.Signed)
	var custom map[string]json.RawMessage
	if json.Unmarshal(u.Signed["Custom"], &custom) == nil {
		set(custom)
	}
	return h
}

func (m *mediaServer) put(ctx context.Context, u *uploadTarget, body io.ReadSeeker, size int64) error {
	method := u.Method
	if method == "" {
		method = "PUT"
	}
	req, err := http.NewRequestWithContext(ctx, method, u.URL, io.NopCloser(body))
	if err != nil {
		return err
	}
	// no kind of content is told: the storage takes only signed headers
	req.Header = u.headers()
	req.ContentLength = size
	if h := req.Header.Get("Host"); h != "" {
		req.Host = h
	}
	resp, err := m.http.Do(req)
	if err != nil {
		return err
	}
	resp.Body.Close()
	if resp.StatusCode/100 != 2 {
		return fmt.Errorf("the file was not stored: %s", resp.Status)
	}
	return nil
}

// upload stores a file, and for a video a larger still picture beside it.
func (m *mediaServer) upload(ctx context.Context, path string, kind int, still []byte, community bool) (*remoteFile, error) {
	in, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer in.Close()
	about, err := in.Stat()
	if err != nil {
		return nil, err
	}
	scratch, err := os.CreateTemp("", "uc-viber-*")
	if err != nil {
		return nil, err
	}
	defer scratch.Close()
	defer os.Remove(scratch.Name())
	key, sum, err := encryptFile(in, scratch)
	if err != nil {
		return nil, err
	}
	v := describe(kind, community)
	v.Set("flsz", fmt.Sprint(about.Size()))
	v.Set("cksm", sum)
	var sealed bytes.Buffer
	var stillKey *mediaKey
	if len(still) > 0 {
		var stillSum string
		if stillKey, stillSum, err = encryptFile(bytes.NewReader(still), &sealed); err != nil {
			return nil, err
		}
		v.Add("fltp", "jpg")
		v.Add("flsz", fmt.Sprint(sealed.Len()))
		v.Add("cksm", stillSum)
		v.Set("vrnt", "400")
	}
	resp, err := m.call(ctx, "ALLOC", m.url(m.up, filePath(kind), v))
	if err != nil {
		return nil, err
	}
	b, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	resp.Body.Close()
	if err != nil {
		return nil, err
	}
	if resp.StatusCode/100 != 2 {
		return nil, fmt.Errorf("Viber has no place for the file: %s", resp.Status)
	}
	var place struct {
		Media struct {
			ObjectID      words
			Upload        uploadTarget
			UploadVariant *uploadTarget
		}
	}
	if err := json.Unmarshal(b, &place); err != nil {
		return nil, fmt.Errorf("Viber's media server answers something unreadable: %w", err)
	}
	object, err := objectID(string(place.Media.ObjectID))
	if err != nil {
		return nil, err
	}
	if _, err := scratch.Seek(0, io.SeekStart); err != nil {
		return nil, err
	}
	if err := m.put(ctx, &place.Media.Upload, scratch, about.Size()); err != nil {
		return nil, err
	}
	out := &remoteFile{Object: object, Key: key.encode(), Size: about.Size(), Kind: kind, Hash: sum}
	if stillKey != nil && place.Media.UploadVariant != nil {
		if err := m.put(ctx, place.Media.UploadVariant, bytes.NewReader(sealed.Bytes()), int64(sealed.Len())); err != nil {
			return nil, err
		}
		out.ThumbKey = stillKey.encode()
	}
	return out, nil
}

// objectID: 16 hexadecimal digits, or a decimal number.
func objectID(s string) (int64, error) {
	base := 10
	if len(s) == 16 || strings.ContainsAny(s, "abcdefABCDEF") {
		base = 16
	}
	n, err := strconv.ParseUint(s, base, 64)
	return int64(n), err
}

// download fetches a message's file to a place, which gets it whole or not
// at all.
func (m *mediaServer) download(ctx context.Context, f *remoteFile, to string, community bool) error {
	if f.Download == "" {
		return errors.New("the file is only on the phone")
	}
	v := describe(f.Kind, community)
	v.Set("dlid", f.Download)
	return m.fetch(ctx, m.url(m.down, filePath(f.Kind), v), decodeMediaKey(f.Key), to, maxFile)
}

// archive fetches the chats a phone has left for this computer.
func (m *mediaServer) archive(ctx context.Context, id string, key *mediaKey, to string) error {
	v := describe(fileDocument, false)
	v.Set("dlid", id)
	return m.fetch(ctx, m.url(m.down, filePath(fileDocument), v), key, to, maxArchive)
}

// photo: of a "person", "group" or "community".
func (m *mediaServer) photo(ctx context.Context, id, owner, to string) error {
	v := url.Values{"fltp": {"jpg"}, "vrnt": {"720"}, "dlid": {id}}
	path := map[string]string{"person": "user_photo", "group": "group_chat", "community": "public_group"}[owner]
	if owner != "person" {
		v.Set("usag", "icon")
	}
	return m.fetch(ctx, m.url(m.down, path, v), nil, to, maxFile)
}

// fetch: Viber's server says where the file really is, at another company's
// storage; that one gets no pass.
func (m *mediaServer) fetch(ctx context.Context, at string, key *mediaKey, to string, most int64) error {
	resp, err := m.call(ctx, "GET", at)
	if err != nil {
		return err
	}
	why, _ := io.ReadAll(io.LimitReader(resp.Body, 4<<10))
	resp.Body.Close()
	next, err := resp.Location()
	if err != nil {
		if resp.StatusCode == http.StatusNotFound || resp.StatusCode == http.StatusGone {
			return errors.New("Viber does not keep the file any more")
		}
		return fmt.Errorf("the file can't be had: %s%s", resp.Status, reason(why))
	}
	return fetchURL(ctx, m.http, next.String(), key, to, most, nil)
}

// fetchURL gets an open address. ok, when given, says of each address on the
// way whether to go there.
func fetchURL(ctx context.Context, client *http.Client, at string, key *mediaKey, to string, most int64, ok func(string) bool) error {
	for range 6 {
		if ok != nil && !ok(at) {
			return errors.New("the file is somewhere this helper does not go")
		}
		req, err := http.NewRequestWithContext(ctx, "GET", at, nil)
		if err != nil {
			return err
		}
		resp, err := client.Do(req)
		if err != nil {
			return err
		}
		defer resp.Body.Close()
		if next, err := resp.Location(); err == nil && resp.StatusCode/100 == 3 {
			at = next.String()
			continue
		}
		if resp.StatusCode != http.StatusOK {
			return fmt.Errorf("the file can't be had: %s", resp.Status)
		}
		return keep(io.LimitReader(resp.Body, most+1), key, to, most)
	}
	return errors.New("sent from server to server too many times")
}

func keep(in io.Reader, key *mediaKey, to string, most int64) error {
	if err := os.MkdirAll(filepath.Dir(to), 0o700); err != nil {
		return err
	}
	part, err := os.CreateTemp(filepath.Dir(to), ".part-*")
	if err != nil {
		return err
	}
	defer os.Remove(part.Name())
	if key != nil {
		err = decryptFile(in, part, key)
	} else {
		_, err = io.Copy(part, in)
	}
	about, e := part.Stat()
	if err = errors.Join(err, e, part.Close()); err != nil {
		return err
	}
	if about.Size() > most {
		return errors.New("the file is too large")
	}
	return os.Rename(part.Name(), to)
}

// Getting files ready to be sent: ffmpeg, which the window needs as well.

func ffmpeg(ctx context.Context, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, "ffmpeg", append([]string{"-v", "error", "-nostdin", "-y"}, args...)...)
	var said bytes.Buffer
	cmd.Stderr = &said
	out, err := cmd.Output()
	if errors.Is(err, exec.ErrNotFound) {
		return nil, errors.New("ffmpeg is needed for pictures and videos")
	}
	if err != nil {
		line, _, _ := strings.Cut(strings.TrimSpace(said.String()), "\n")
		return nil, fmt.Errorf("ffmpeg: %s", first(line, err.Error()))
	}
	return out, nil
}

type measured struct {
	w, h  int
	ms    int64
	codec string
}

func measure(ctx context.Context, path string) (m measured, err error) {
	out, err := exec.CommandContext(ctx, "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
		"stream=width,height,codec_name:stream_side_data=rotation:format=duration", "-of", "json", "file:"+path).Output()
	if err != nil {
		return m, fmt.Errorf("the file can't be read: %w", err)
	}
	var is struct {
		Streams []struct {
			Codec string `json:"codec_name"`
			W     int    `json:"width"`
			H     int    `json:"height"`
			Side  []struct {
				Rotation float64 `json:"rotation"`
			} `json:"side_data_list"`
		} `json:"streams"`
		Format struct {
			Duration string `json:"duration"`
		} `json:"format"`
	}
	if err := json.Unmarshal(out, &is); err != nil || len(is.Streams) == 0 {
		return m, errors.New("there is no picture in the file")
	}
	s := is.Streams[0]
	m.w, m.h, m.codec = s.W, s.H, s.Codec
	for _, d := range s.Side {
		if int(d.Rotation)%180 != 0 {
			m.w, m.h = m.h, m.w
		}
	}
	secs, _ := strconv.ParseFloat(is.Format.Duration, 64)
	m.ms = int64(secs * 1000)
	return m, nil
}

// still: the first picture of a file as a JPEG no larger than side, and for
// one that travels in a message, no more than 10 KB of it.
func still(ctx context.Context, path string, side, most int) ([]byte, error) {
	for quality := 4; ; quality += 6 {
		scale := fmt.Sprintf("scale='min(%d,iw)':'min(%d,ih)':force_original_aspect_ratio=decrease", side, side)
		b, err := ffmpeg(ctx, "-i", "file:"+path, "-map_metadata", "-1", "-frames:v", "1", "-vf", scale, "-pix_fmt", "yuvj420p",
			"-q:v", fmt.Sprint(quality), "-f", "image2pipe", "-c:v", "mjpeg", "-")
		if err != nil || most == 0 || len(b) <= most {
			return b, err
		}
		if quality > 20 {
			quality, side = 4, side*2/3
			if side < 32 {
				return nil, nil // it goes without
			}
		}
	}
}

// prepared: a file as it goes out, in a place of its own when it had to be
// changed.
type prepared struct {
	path         string
	c            content
	thumb, still []byte
}

// prepare: photos are written anew, which turns them upright; from them and
// from videos goes what tells where they were taken.
func prepare(ctx context.Context, path, caption, dir string) (*prepared, error) {
	about, err := os.Stat(path)
	if err != nil {
		return nil, err
	}
	if !about.Mode().IsRegular() {
		return nil, errors.New("not a file")
	}
	if about.Size() > maxFile {
		return nil, errors.New("Viber takes files of up to 200 MB")
	}
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	name := filepath.Base(path)
	bare := strings.TrimSuffix(name, filepath.Ext(name))
	own := filepath.Join(dir, "out-"+hex.EncodeToString(random(8)))
	p := &prepared{path: path}
	file := func(kind int, name string) *remoteFile { return &remoteFile{Name: name, Kind: kind} }
	switch strings.ToLower(filepath.Ext(name)) {
	case ".jpg", ".jpeg", ".png", ".webp", ".heic", ".avif", ".bmp":
		p.path = own + ".jpg"
		if _, err := ffmpeg(ctx, "-i", "file:"+path, "-map_metadata", "-1", "-frames:v", "1", "-vf",
			"scale='min(2560,iw)':'min(2560,ih)':force_original_aspect_ratio=decrease", "-pix_fmt", "yuvj420p", "-q:v", "3", p.path); err != nil {
			return nil, err
		}
		m, err := measure(ctx, p.path)
		if err != nil {
			return nil, err
		}
		p.c = content{Kind: "photo", Text: caption, W: m.w, H: m.h, File: file(filePhoto, bare+".jpg")}
	case ".gif":
		m, err := measure(ctx, path)
		if err != nil {
			return nil, err
		}
		p.c = content{Kind: "gif", W: m.w, H: m.h, File: file(fileDocument, name)}
	case ".mp4", ".mov", ".m4v", ".mkv", ".webm":
		p.path = own + ".mp4"
		// only what every phone plays goes as a video
		m, err := measure(ctx, path)
		if err == nil && (m.codec == "h264" || m.codec == "hevc") {
			_, err = ffmpeg(ctx, "-i", "file:"+path, "-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy", "-c:a", "aac",
				"-map_metadata", "-1", "-movflags", "+faststart", p.path)
		} else if err == nil {
			_, err = ffmpeg(ctx, "-i", "file:"+path, "-map", "0:v:0", "-map", "0:a:0?", "-c:v", "libx264", "-preset", "veryfast", "-crf", "24",
				"-pix_fmt", "yuv420p", "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-c:a", "aac", "-map_metadata", "-1", "-movflags", "+faststart", p.path)
		}
		if err != nil {
			os.Remove(p.path)
			p.path = path
			p.c = content{Kind: "file", File: file(fileDocument, name)}
			return p, nil
		}
		if m, err = measure(ctx, p.path); err != nil {
			return nil, err
		}
		p.c = content{Kind: "video", Text: caption, W: m.w, H: m.h, Ms: m.ms, File: file(fileVideo, bare+".mp4")}
		if p.still, err = still(ctx, p.path, 640, 0); err != nil {
			return nil, err
		}
	default:
		p.c = content{Kind: "file", File: file(fileDocument, name)}
		return p, nil
	}
	p.thumb, err = still(ctx, p.path, 320, 10<<10)
	return p, err
}

// reason: what the media server doesn't like, in its own words.
func reason(b []byte) string {
	if m := refusal.FindSubmatch(b); m != nil {
		what, _, _ := strings.Cut(string(m[1]), " value was") // the value may name a file
		return " (" + what + ")"
	}
	return ""
}

var refusal = regexp.MustCompile(`"Call-Details"\s*:\s*"([^"]{1,80})`)
