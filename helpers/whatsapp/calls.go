// Voice calls with one person (docs/PROTOCOL.md, v12 and v28). The call
// itself is meowcaller's (./meowcaller); microphone and speakers are
// uc-wavoice's, a small C program beside this one: Go reaches PulseAudio only
// through C, and this helper is built without it.
package main

import (
	"bufio"
	"context"
	"encoding/binary"
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"

	"underchat/uc-whatsapp/meowcaller"
)

// How long their phone rings before we give up (WhatsApp leaves that to us).
const ringFor = 60 * time.Second

// line is what we need of a *meowcaller.Call (the tests have their own).
type line interface {
	ID() string
	Answer() error
	Reject() error
	Hangup() error
	SetMuted(bool) error
	Play(meowcaller.AudioSource) *meowcaller.Player
	Receive(meowcaller.AudioSink)
	OnPeerAccept(func())
	OnReady(func())
	OnEnd(func(string))
	OnMuteState(func(bool))
}

type waCall struct {
	l        line // nil while an outgoing one is being placed
	id, chat string
	incoming bool
	answered bool
	state    string
	why      string // the reason of an end we chose ourselves
	micOff   bool
	soundOff bool
	theirMic bool // theirs is off
	sound    *sound
	giveUp   *time.Timer
}

// calls: the one call there can be, and the sound settings for the next ones.
type calls struct {
	a    *app
	mu   sync.Mutex
	cli  *meowcaller.Client
	err  error // why calls can't work
	now  *waCall
	conf soundConf
	// for the tests
	dial func(chat string) (line, error)
	prog string
}

type soundConf struct {
	input, output, voice, sample string
}

// hook ties calls to a new WhatsApp client; before it connects.
func (k *calls) hook(wa *whatsmeow.Client) {
	c := meowcaller.NewClient(wa, meowcaller.WithOfferGate(k.wanted))
	c.OnIncomingCall(func(call *meowcaller.Call) { k.incoming(call, call.Peer()) })
	k.mu.Lock()
	defer k.mu.Unlock()
	k.cli, k.err = c, c.HookError()
	if k.err != nil {
		k.a.log.Warnf("no calls: %v", k.err)
	}
}

// wanted: which calls ring here. Group and video calls, and a second one
// during a call, are left alone: they ring on the phone as before.
func (k *calls) wanted(o meowcaller.IncomingOffer) bool {
	k.mu.Lock()
	defer k.mu.Unlock()
	return !o.Group && !o.Video && k.now == nil
}

// A call's offer says who the hidden id ("LID") calling is: kept, so the call
// is in the person's chat.
func (a *app) onCallOffer(e *events.CallOffer) {
	lid, pn := e.CallCreator.ToNonAD(), e.CallCreatorAlt.ToNonAD()
	if lid.Server == types.DefaultUserServer {
		lid, pn = pn, lid
	}
	cli := a.client()
	if cli == nil || cli.Store.LIDs == nil || lid.Server != types.HiddenUserServer || pn.Server != types.DefaultUserServer {
		return
	}
	ctx, cancel := ctx15()
	defer cancel()
	if err := cli.Store.LIDs.PutLIDMapping(ctx, lid, pn); err != nil {
		a.log.Warnf("caller's id: %v", err)
	}
}

// tell sends the call's event; under k.mu.
func (k *calls) tell(c *waCall, reason string) {
	who := k.a.personName(c.chat)
	ev := map[string]any{"ev": "call", "call": c.id, "chat": c.chat, "who": who, "incoming": c.incoming, "state": c.state,
		"mic_off": c.micOff, "sound_off": c.soundOff,
		"people": []map[string]any{
			{"id": "me", "me": true, "mic_off": c.micOff, "sound_off": c.soundOff},
			{"id": c.chat, "name": who, "avatar": "p:" + c.chat, "me": false, "mic_off": c.theirMic},
		}}
	if reason != "" {
		ev["reason"] = reason
	}
	emit(ev)
}

// watch follows a call's own news.
func (k *calls) watch(c *waCall) {
	on := func(f func()) {
		k.mu.Lock()
		defer k.mu.Unlock()
		if k.now == c {
			f()
		}
	}
	c.l.OnPeerAccept(func() {
		on(func() {
			if c.state == "calling" {
				k.connecting(c)
			}
		})
	})
	c.l.OnReady(func() {
		on(func() {
			if c.state == "connecting" {
				c.state = "active"
				k.tell(c, "")
			}
		})
	})
	c.l.OnMuteState(func(off bool) {
		on(func() {
			c.theirMic = off
			k.tell(c, "")
		})
	})
	c.l.OnEnd(func(reason string) { on(func() { k.ended(c, reason) }) })
}

// connecting: both said yes; the sound starts. Under k.mu.
func (k *calls) connecting(c *waCall) {
	if c.giveUp != nil {
		c.giveUp.Stop()
	}
	c.answered = true
	c.state = "connecting"
	k.tell(c, "")
	s, err := k.startSound(c)
	if err != nil {
		emitErr("sound of the call: %v", err)
		return
	}
	c.sound = s
	c.l.Play(s)
	c.l.Receive(s)
}

// ended: gone, for whatever reason; under k.mu.
func (k *calls) ended(c *waCall, reason string) {
	if c.giveUp != nil {
		c.giveUp.Stop()
	}
	if c.sound != nil {
		c.sound.stop()
	}
	k.now = nil
	state, why := endOf(c, reason)
	c.state = state
	k.tell(c, why)
}

// endOf puts the end of a call in the protocol's words.
func endOf(c *waCall, reason string) (state, why string) {
	switch {
	case c.why != "":
		return "ended", c.why
	case reason == "accepted_elsewhere":
		return "ended", "answered on another device"
	case reason == "rejected_elsewhere":
		return "ended", "declined on another device"
	case reason == "media_lost":
		return "ended", "disconnected"
	case strings.HasPrefix(reason, "server:"):
		return "failed", "WhatsApp refused the call (" + strings.TrimPrefix(reason, "server:") + ")"
	case reason == "offer_failed":
		return "failed", "could not reach WhatsApp"
	case c.answered:
		return "ended", "hung up"
	case c.incoming:
		return "ended", "missed"
	case reason == "rejected":
		return "ended", "declined"
	}
	return "ended", "no answer"
}

func (k *calls) incoming(l line, peer types.JID) {
	c := &waCall{l: l, id: l.ID(), chat: k.a.canon(peer).String(), incoming: true, state: "ringing"}
	k.mu.Lock()
	if k.now != nil {
		k.mu.Unlock()
		return // it rings on the phone
	}
	k.now = c
	k.tell(c, "")
	k.mu.Unlock()
	k.watch(c)
}

// call rings a person.
func (k *calls) call(chat string) {
	c := &waCall{id: "out-" + strconv.FormatInt(time.Now().UnixMilli(), 36), chat: chat, state: "calling"}
	k.mu.Lock()
	j, err := types.ParseJID(chat)
	switch {
	case k.now != nil:
		k.mu.Unlock()
		emitErr("already in a call")
		return
	case err != nil || (j.Server != types.DefaultUserServer && j.Server != types.HiddenUserServer) || k.a.isMe(chat):
		c.state = "failed"
		k.tell(c, "calls go to one person")
		k.mu.Unlock()
		return
	case k.err != nil || (k.cli == nil && k.dial == nil):
		c.state = "failed"
		k.tell(c, "calls don't work with this version of WhatsApp's library")
		k.mu.Unlock()
		return
	}
	k.now = c
	k.tell(c, "")
	dial, cli := k.dial, k.cli
	k.mu.Unlock()
	if dial == nil {
		dial = func(chat string) (line, error) {
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			l, err := cli.Call(ctx, chat)
			if err != nil {
				return nil, err // not a nil *Call in a line
			}
			return l, nil
		}
	}
	l, err := dial(chat)
	k.mu.Lock()
	if err != nil {
		if k.now == c {
			k.now = nil
			c.state = "failed"
			k.tell(c, err.Error())
		}
		k.mu.Unlock()
		return
	}
	if k.now != c { // hung up before it rang
		k.mu.Unlock()
		l.Hangup()
		return
	}
	c.l = l
	c.giveUp = time.AfterFunc(ringFor, func() { k.end(c, "no answer") })
	muted := c.micOff
	k.mu.Unlock()
	k.watch(c)
	if muted {
		l.SetMuted(true)
	}
}

func (k *calls) answer() {
	k.mu.Lock()
	c := k.now
	if c == nil || c.state != "ringing" {
		k.mu.Unlock()
		return
	}
	k.connecting(c)
	muted := c.micOff
	k.mu.Unlock()
	if err := c.l.Answer(); err != nil {
		k.a.log.Warnf("answer: %v", err)
		k.end(c, "could not answer")
		return
	}
	if muted {
		c.l.SetMuted(true)
	}
}

// hangup ends the call, or turns a ringing one down.
func (k *calls) hangup() {
	k.mu.Lock()
	c := k.now
	k.mu.Unlock()
	if c != nil {
		k.end(c, "")
	}
}

func (k *calls) end(c *waCall, why string) {
	k.mu.Lock()
	if k.now != c {
		k.mu.Unlock()
		return
	}
	turnDown := c.state == "ringing"
	if why == "" {
		why = "hung up"
		if turnDown {
			why = "declined"
		}
	}
	c.why = why
	// said at once: the network may take its time, or be gone
	k.ended(c, "")
	l := c.l
	k.mu.Unlock()
	if l == nil {
		return // still being placed: call() sees it
	}
	end := l.Hangup
	if turnDown {
		end = l.Reject
	}
	if err := end(); err != nil {
		k.a.log.Warnf("hang up: %v", err)
	}
}

func (k *calls) mute(on bool) {
	k.mu.Lock()
	c := k.now
	if c == nil {
		k.mu.Unlock()
		return
	}
	c.micOff = on
	c.sound.send(map[string]any{"mute": on})
	k.tell(c, "")
	l, out := c.l, c.state != "ringing"
	k.mu.Unlock()
	if l != nil && out {
		if err := l.SetMuted(on); err != nil {
			k.a.log.Warnf("mute: %v", err)
		}
	}
}

func (k *calls) deafen(on bool) {
	k.mu.Lock()
	defer k.mu.Unlock()
	if c := k.now; c != nil {
		c.soundOff = on
		c.sound.send(map[string]any{"deaf": on})
		k.tell(c, "")
	}
}

func (k *calls) devices(in, out string) {
	k.mu.Lock()
	defer k.mu.Unlock()
	k.conf.input, k.conf.output = in, out
	if k.now != nil {
		k.now.sound.send(map[string]any{"input": in, "output": out})
	}
}

func (k *calls) voice(mode, sample string, learn bool) {
	k.mu.Lock()
	defer k.mu.Unlock()
	if mode != "" {
		k.conf.voice = mode
	}
	if sample != "" {
		k.conf.sample = sample
	}
	if k.now != nil {
		m := map[string]any{}
		if mode != "" {
			m["voice"] = mode
		}
		if learn {
			m["voice_learn"] = true
		}
		k.now.sound.send(m)
	}
}

// sound is uc-wavoice, running for one call: meowcaller takes the microphone
// from it (an AudioSource) and gives it what they say (an AudioSink).
type sound struct {
	cmd   *exec.Cmd
	ctl   io.WriteCloser
	lines chan []byte
	to    *os.File // their sound
	from  *os.File // our microphone
	once  sync.Once

	mu  sync.Mutex
	mic []float32
}

// What the microphone may be ahead: more is delay nobody gets back.
const micAhead = 3 * meowcaller.FrameSamples

// startSound; under k.mu.
func (k *calls) startSound(c *waCall) (*sound, error) {
	prog := k.prog
	if prog == "" {
		me, err := os.Executable()
		if err != nil {
			return nil, err
		}
		prog = filepath.Join(filepath.Dir(me), "uc-wavoice")
	}
	theirs, to, err := os.Pipe()
	if err != nil {
		return nil, err
	}
	from, mine, err := os.Pipe()
	if err != nil {
		theirs.Close()
		to.Close()
		return nil, err
	}
	cmd := exec.Command(prog)
	cmd.Stderr = os.Stderr
	cmd.ExtraFiles = []*os.File{theirs, mine}
	ctl, err := cmd.StdinPipe()
	var news io.ReadCloser
	if err == nil {
		news, err = cmd.StdoutPipe()
	}
	if err == nil {
		err = cmd.Start()
	}
	theirs.Close()
	mine.Close()
	if err != nil {
		to.Close()
		from.Close()
		return nil, err
	}
	s := &sound{cmd: cmd, ctl: ctl, lines: make(chan []byte, 64), to: to, from: from}
	go func(lines chan []byte) {
		for b := range lines {
			ctl.Write(b)
		}
		ctl.Close()
	}(s.lines)
	s.send(map[string]any{"input": k.conf.input, "output": k.conf.output, "voice": k.conf.voice, "voice_sample": k.conf.sample,
		"mute": c.micOff, "deaf": c.soundOff})
	go s.readMic()
	go func() {
		sc := bufio.NewScanner(news)
		for sc.Scan() {
			var n struct {
				Speaking, Voice, Error string
				On                     bool
			}
			if json.Unmarshal(sc.Bytes(), &n) != nil {
				continue
			}
			switch {
			case n.Speaking != "":
				who := "me"
				if n.Speaking == "them" {
					who = c.chat
				}
				emit(map[string]any{"ev": "call_speaking", "call": c.id, "user": who, "on": n.On})
			case n.Voice != "":
				emit(map[string]any{"ev": "call_voice", "what": n.Voice})
			case n.Error != "":
				emitErr("%s", n.Error)
			}
		}
		cmd.Wait()
	}()
	return s, nil
}

// send: nil and a stopped one take it too. Under k.mu (as stop is).
func (s *sound) send(m map[string]any) {
	if s == nil || s.lines == nil || len(m) == 0 {
		return
	}
	b, _ := json.Marshal(m)
	select {
	case s.lines <- append(b, '\n'):
	default: // it hangs
	}
}

func (s *sound) stop() {
	if s.lines != nil {
		close(s.lines) // its stdin closes: it ends
		s.lines = nil
	}
	s.Close()
}

// Close is meowcaller's end of both pipes.
func (s *sound) Close() error {
	s.once.Do(func() {
		s.to.Close()
		s.from.Close()
		// one that hangs (a sound server that does) doesn't outlive the call
		time.AfterFunc(3*time.Second, func() { s.cmd.Process.Kill() })
	})
	return nil
}

func (s *sound) readMic() {
	b := make([]byte, 2*meowcaller.FrameSamples)
	for {
		if _, err := io.ReadFull(s.from, b); err != nil {
			return
		}
		s.mu.Lock()
		for i := 0; i < len(b); i += 2 {
			s.mic = append(s.mic, float32(int16(binary.LittleEndian.Uint16(b[i:])))/32768)
		}
		if n := len(s.mic) - micAhead; n > 0 {
			s.mic = append([]float32(nil), s.mic[n:]...)
		}
		s.mu.Unlock()
	}
}

// ReadFrame is asked every 60 ms and must not wait: nothing is silence.
func (s *sound) ReadFrame() ([]float32, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.mic) < meowcaller.FrameSamples {
		return nil, nil
	}
	f := append([]float32(nil), s.mic[:meowcaller.FrameSamples]...)
	s.mic = s.mic[:copy(s.mic, s.mic[meowcaller.FrameSamples:])]
	return f, nil
}

// WriteFrame: what they say. Late is lost, the call goes on.
func (s *sound) WriteFrame(f []float32) error {
	b := make([]byte, 2*len(f))
	for i, v := range f {
		binary.LittleEndian.PutUint16(b[2*i:], uint16(int16(max(-32768, min(32767, v*32768)))))
	}
	s.to.SetWriteDeadline(time.Now().Add(20 * time.Millisecond))
	s.to.Write(b)
	return nil
}
