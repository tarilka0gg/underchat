package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"go.mau.fi/whatsmeow/types"

	"underchat/uc-whatsapp/meowcaller"
	"underchat/uc-whatsapp/meowcaller/mlow"
)

// The test program stands in for uc-wavoice too: what it hears on fd 3 is its
// microphone on fd 4, and the lines it gets go to the file WAVOICE_LOG.
func TestMain(m *testing.M) {
	log := os.Getenv("WAVOICE_LOG")
	if log == "" {
		os.Exit(m.Run())
	}
	go io.Copy(os.NewFile(4, "mic"), os.NewFile(3, "them"))
	fmt.Println(`{"speaking":"them","on":true}`)
	f, _ := os.Create(log)
	io.Copy(f, os.Stdin)
	fmt.Fprintln(f, "closed")
	os.Exit(0)
}

// fakeLine is the other side of a call.
type fakeLine struct {
	mu            sync.Mutex
	did           []string
	accept, ready func()
	end           func(string)
	theirMute     func(bool)
	src           meowcaller.AudioSource
	sink          meowcaller.AudioSink
	answerErr     error
}

func (l *fakeLine) note(s string) error {
	l.mu.Lock()
	l.did = append(l.did, s)
	l.mu.Unlock()
	return nil
}
func (l *fakeLine) done() string  { l.mu.Lock(); defer l.mu.Unlock(); return strings.Join(l.did, " ") }
func (l *fakeLine) ID() string    { return "C1" }
func (l *fakeLine) Answer() error { l.note("answer"); return l.answerErr }
func (l *fakeLine) Reject() error { l.note("reject"); l.end("rejected"); return nil }
func (l *fakeLine) Hangup() error {
	l.note("hangup")
	if l.end != nil {
		l.end("hangup")
	}
	return nil
}
func (l *fakeLine) SetMuted(on bool) error { return l.note(fmt.Sprint("mute=", on)) }
func (l *fakeLine) Play(s meowcaller.AudioSource) *meowcaller.Player {
	l.src = s
	return nil
}
func (l *fakeLine) Receive(s meowcaller.AudioSink) { l.sink = s }
func (l *fakeLine) OnPeerAccept(f func())          { l.accept = f }
func (l *fakeLine) OnReady(f func())               { l.ready = f }
func (l *fakeLine) OnEnd(f func(string))           { l.end = f }
func (l *fakeLine) OnMuteState(f func(bool))       { l.theirMute = f }

// events catches what the helper says.
type said struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *said) Write(p []byte) (int, error) { s.mu.Lock(); defer s.mu.Unlock(); return s.b.Write(p) }

func (s *said) all() (evs []map[string]any) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, l := range strings.Split(strings.TrimSpace(s.b.String()), "\n") {
		var m map[string]any
		if json.Unmarshal([]byte(l), &m) == nil {
			evs = append(evs, m)
		}
	}
	return
}

// states: "ringing connecting active ended:hung up"
func (s *said) states() string {
	var o []string
	last := ""
	for _, e := range s.all() {
		if e["ev"] != "call" || e["state"] == last {
			continue
		}
		last = e["state"].(string)
		if r, ok := e["reason"]; ok {
			o = append(o, last+":"+r.(string))
		} else {
			o = append(o, last)
		}
	}
	return strings.Join(o, " ")
}

func callApp(t *testing.T) (*app, *fakeLine, *said, string) {
	t.Helper()
	a := testApp(t)
	s := &said{}
	outMu.Lock()
	old := out
	out = bufio.NewWriter(s)
	outMu.Unlock()
	t.Cleanup(func() { outMu.Lock(); out = old; outMu.Unlock() })
	log := filepath.Join(t.TempDir(), "log")
	t.Setenv("WAVOICE_LOG", log)
	l := &fakeLine{}
	a.calls.a = a
	a.calls.prog, _ = os.Executable()
	a.calls.dial = func(string) (line, error) { return l, nil }
	a.calls.voice("noise", "/v.pcm", false)
	return a, l, s, log
}

func until(t *testing.T, what string, ok func() bool) {
	t.Helper()
	for range 300 {
		if ok() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("never: " + what)
}

func annJID() types.JID { j, _ := types.ParseJID(ann); return j }

func TestCallOutgoing(t *testing.T) {
	a, l, s, log := callApp(t)
	k := &a.calls
	k.devices("mic1", "")
	k.call(ann)
	k.mute(true) // while it rings there
	k.call(group)
	l.accept()
	l.ready()
	l.theirMute(true)
	// their sound goes to the program, its microphone to them
	tone := make([]float32, meowcaller.FrameSamples)
	for i := range tone {
		tone[i] = float32(math.Sin(float64(i) / 10))
	}
	l.sink.WriteFrame(tone)
	var back []float32
	until(t, "the microphone", func() bool { back, _ = l.src.ReadFrame(); return back != nil })
	for i := range tone {
		if math.Abs(float64(tone[i]-back[i])) > 2.0/32768 {
			t.Fatalf("sample %d: %v became %v", i, tone[i], back[i])
		}
	}
	if f, err := l.src.ReadFrame(); f != nil || err != nil {
		t.Fatal("no more sound is silence, not an end")
	}
	k.deafen(true)
	k.hangup()
	k.hangup()
	if got := s.states(); got != "calling connecting active ended:hung up" {
		t.Fatal(got)
	}
	if l.done() != "mute=true hangup" {
		t.Fatal(l.done())
	}
	until(t, "the sound's end", func() bool { b, _ := os.ReadFile(log); return bytes.Contains(b, []byte("closed")) })
	b, _ := os.ReadFile(log)
	lines := strings.Split(string(b), "\n")
	if want := `{"deaf":false,"input":"mic1","mute":true,"output":"","voice":"noise","voice_sample":"/v.pcm"}`; lines[0] != want || lines[1] != `{"deaf":true}` {
		t.Fatal(string(b))
	}
	until(t, "who talks", func() bool {
		for _, e := range s.all() {
			if e["ev"] == "call_speaking" && e["user"] == ann && e["on"] == true {
				return true
			}
		}
		return false
	})
	// the last event before the end: their mute shows
	for _, e := range s.all() {
		if e["ev"] == "error" && e["text"] != "already in a call" {
			t.Fatal(e)
		}
	}
}

func TestCallEnds(t *testing.T) {
	for _, c := range []struct{ name, want string }{
		{"declined there", "calling ended:declined"},
		{"refused", "calling failed:WhatsApp refused the call (401)"},
		{"missed", "ringing ended:missed"},
		{"phone took it", "ringing ended:answered on another device"},
		{"turned down", "ringing ended:declined"},
		{"they hang up", "ringing connecting active ended:hung up"},
		{"lost", "ringing connecting active ended:disconnected"},
		{"could not answer", "ringing connecting ended:could not answer"},
		{"group", "failed:calls go to one person"},
	} {
		t.Run(c.name, func(t *testing.T) {
			a, l, s, _ := callApp(t)
			k := &a.calls
			if strings.HasPrefix(c.want, "calling") {
				k.call(ann)
			} else if c.name != "group" {
				k.incoming(l, annJID())
			}
			switch c.name {
			case "declined there":
				l.end("rejected")
			case "refused":
				l.end("server:401")
			case "missed":
				l.end("")
			case "phone took it":
				l.end("accepted_elsewhere")
			case "turned down":
				k.hangup()
				if l.done() != "reject" {
					t.Fatal(l.done())
				}
			case "they hang up", "lost":
				k.answer()
				l.ready()
				l.end(map[string]string{"lost": "media_lost"}[c.name])
			case "could not answer":
				l.answerErr = io.ErrUnexpectedEOF
				k.answer()
			case "group":
				k.call(group)
			}
			if got := s.states(); got != c.want {
				t.Fatalf("%s\nwanted %s", got, c.want)
			}
			if k.now != nil {
				t.Fatal("still in a call")
			}
		})
	}
}

// Hung up while the offer is still being made: their phone must not go on ringing.
func TestCallHungUpEarly(t *testing.T) {
	a, l, s, _ := callApp(t)
	k := &a.calls
	gate := make(chan bool)
	k.dial = func(string) (line, error) { <-gate; return l, nil }
	done := make(chan bool)
	go func() { k.call(ann); close(done) }()
	until(t, "calling", func() bool { return s.states() == "calling" })
	k.hangup()
	gate <- true
	<-done
	if l.done() != "hangup" || s.states() != "calling ended:hung up" {
		t.Fatal(l.done(), s.states())
	}
}

func TestCallWanted(t *testing.T) {
	a, l, _, _ := callApp(t)
	k := &a.calls
	if !k.wanted(meowcaller.IncomingOffer{}) || k.wanted(meowcaller.IncomingOffer{Group: true}) || k.wanted(meowcaller.IncomingOffer{Video: true}) {
		t.Fatal("one person's voice calls, nothing else")
	}
	k.incoming(l, annJID())
	if k.wanted(meowcaller.IncomingOffer{}) {
		t.Fatal("a second call rings on the phone only")
	}
}

// What the codec makes of a voice-like sound must still be that sound.
func TestCallCodec(t *testing.T) {
	enc, dec := mlow.NewMlowEncoder(), mlow.NewMlowDecoder()
	const n = meowcaller.FrameSamples
	var in, got []float32
	start := time.Now()
	bytes := 0
	for f := range 50 {
		pcm := make([]float32, n)
		for i := range pcm {
			x := float64(f*n+i) / meowcaller.SampleRate
			for h := 1; h <= 8; h++ { // a 150 Hz voice's overtones
				pcm[i] += float32(0.2 / float64(h) * math.Sin(2*math.Pi*150*float64(h)*x))
			}
		}
		b, err := enc.Encode(pcm)
		if err != nil {
			t.Fatal(err)
		}
		bytes += len(b)
		in = append(in, pcm...)
		got = append(got, dec.Decode(b)...)
	}
	took := time.Since(start)
	if len(got) != len(in) {
		t.Fatalf("%d samples became %d", len(in), len(got))
	}
	// each overtone's loudness, and how much of it all is the voice's
	at := func(pcm []float32, hz float64) float64 {
		var re, im float64
		for i, v := range pcm {
			x := 2 * math.Pi * hz * float64(i) / meowcaller.SampleRate
			re, im = re+float64(v)*math.Cos(x), im+float64(v)*math.Sin(x)
		}
		return 2 * (re*re + im*im) / float64(len(pcm))
	}
	all := func(pcm []float32) (e float64) {
		for _, v := range pcm {
			e += float64(v) * float64(v)
		}
		return
	}
	a, b := in[16000:32000], got[16000:32000]
	voice := 0.0
	for h := 1; h <= 8; h++ {
		hz := 150 * float64(h)
		voice += at(b, hz)
		if db := 10 * math.Log10(at(b, hz)/at(a, hz)); math.Abs(db) > 6 {
			t.Errorf("%v Hz: %+.1f dB", hz, db)
		}
	}
	part, loud := voice/all(b), 10*math.Log10(all(b)/all(a))
	t.Logf("3 s of sound: %.0f %% of it the voice, %+.1f dB, %d kbit/s, %v of work", 100*part, loud, bytes*8/3000, took)
	if part < 0.8 || math.Abs(loud) > 3 {
		t.Fatal("does not sound the same")
	}
}

// meowcaller reaches into whatsmeow for the lines about calls: a new version
// of it may move them, and calls would be gone without a word.
func TestCallHook(t *testing.T) {
	a := testApp(t)
	a.calls.a = a
	if err := a.open(t.Context()); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { a.cont.Close() })
	if a.calls.cli == nil || a.calls.err != nil {
		t.Fatal(a.calls.err)
	}
	// and a call before WhatsApp is linked is an error, not the helper's end
	s := &said{}
	outMu.Lock()
	old := out
	out = bufio.NewWriter(s)
	outMu.Unlock()
	a.calls.call(group)
	a.calls.call(ann)
	outMu.Lock()
	out = old
	outMu.Unlock()
	if !strings.HasPrefix(s.states(), "failed:calls go to one person calling failed:") {
		t.Fatal(s.states())
	}
}
