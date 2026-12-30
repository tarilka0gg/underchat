// The wire format: little-endian numbers, strings with a length and a NUL.
// Ported from Nova (MIT, see NOTICE).
package main

import (
	"bytes"
	"encoding/binary"
	"errors"
	"fmt"
	"math"
)

var errMalformed = errors.New("malformed message")

// reader reads a message's fields. The first one that isn't there ends it:
// everything after reads as nothing, and err says so. Newer servers add
// fields and older ones leave them out, so the last ones are read with the
// …Or functions, which take the end of the message as "not said".
type reader struct {
	b   []byte
	err error
}

func (r *reader) fail(what string) {
	if r.err == nil {
		r.err = fmt.Errorf("%w: %s", errMalformed, what)
	}
	r.b = nil
}

func (r *reader) more() bool { return r.err == nil && len(r.b) > 0 }

func (r *reader) raw(n int) []byte {
	if n < 0 || n > len(r.b) || r.err != nil {
		r.fail(fmt.Sprintf("%d bytes needed, %d left", n, len(r.b)))
		if n < 0 || n > 64 {
			n = 0
		}
		return make([]byte, n)
	}
	out := bytes.Clone(r.b[:n])
	if out == nil {
		out = []byte{}
	}
	r.b = r.b[n:]
	return out
}

func (r *reader) skip(n int) { r.raw(n) }

func (r *reader) num(n int) uint64 {
	var b [8]byte
	copy(b[:], r.raw(n))
	return binary.LittleEndian.Uint64(b[:])
}

func (r *reader) u8() int     { return int(r.num(1)) }
func (r *reader) u16() int    { return int(r.num(2)) }
func (r *reader) u32() uint32 { return uint32(r.num(4)) }
func (r *reader) i32() int32  { return int32(r.num(4)) }
func (r *reader) i64() int64  { return int64(r.num(8)) }

// ms: a moment in milliseconds. The server writes some in seconds, even in
// the same field.
func (r *reader) ms() int64 {
	t := r.i64()
	if t < 100_000_000_000 && t > -100_000_000_000 {
		t *= 1000
	}
	return t
}

func (r *reader) str() string {
	b := r.raw(r.u16())
	if len(b) == 0 {
		return ""
	}
	if b[len(b)-1] != 0 {
		r.fail("a string without its end")
		return ""
	}
	return string(bytes.ToValidUTF8(b[:len(b)-1], []byte("\uFFFD")))
}

func (r *reader) bytes() []byte { return r.raw(r.u16()) }

func (r *reader) bytes32() []byte { return r.raw(r.count(int64(r.u32()), 1)) }

// count: how many items follow; a corrupt number is caught before anything
// is made for it.
func (r *reader) count(n int64, size int) int {
	if n*int64(size) > int64(len(r.b)) {
		r.fail(fmt.Sprintf("%d items do not fit in %d bytes", n, len(r.b)))
		return 0
	}
	return int(n)
}

func list[T any](r *reader, size int, read func() T) []T {
	return items(r, int64(r.u16()), size, read)
}

func list32[T any](r *reader, size int, read func() T) []T {
	return items(r, int64(r.u32()), size, read)
}

func items[T any](r *reader, n int64, size int, read func() T) []T {
	out := make([]T, 0, r.count(n, size))
	for i := 0; i < cap(out) && r.err == nil; i++ {
		out = append(out, read())
	}
	return out
}

func (r *reader) u8Or(def int) int {
	if r.more() {
		return r.u8()
	}
	return def
}

func (r *reader) u16Or() int {
	if r.more() {
		return r.u16()
	}
	return 0
}

func (r *reader) u32Or() uint32 {
	if r.more() {
		return r.u32()
	}
	return 0
}

func (r *reader) i64Or() int64 {
	if r.more() {
		return r.i64()
	}
	return 0
}

func (r *reader) strOr() string {
	if r.more() {
		return r.str()
	}
	return ""
}

func (r *reader) bytesOr() []byte {
	if r.more() {
		return r.bytes()
	}
	return []byte{}
}

// writer is the reader's other side.
type writer struct{ b []byte }

func (w *writer) raw(b []byte) *writer { w.b = append(w.b, b...); return w }
func (w *writer) u8(v int) *writer     { w.b = append(w.b, byte(v)); return w }
func (w *writer) u16(v int) *writer {
	w.b = binary.LittleEndian.AppendUint16(w.b, uint16(v))
	return w
}
func (w *writer) u32(v uint32) *writer {
	w.b = binary.LittleEndian.AppendUint32(w.b, v)
	return w
}
func (w *writer) i32(v int32) *writer { return w.u32(uint32(v)) }
func (w *writer) i64(v int64) *writer {
	w.b = binary.LittleEndian.AppendUint64(w.b, uint64(v))
	return w
}
func (w *writer) str(s string) *writer {
	if len(s) >= math.MaxUint16 {
		s = s[:math.MaxUint16-1] // never: messages are limited to half of it
	}
	return w.u16(len(s) + 1).raw([]byte(s)).u8(0)
}
func (w *writer) bytes(b []byte) *writer   { return w.u16(len(b)).raw(b) }
func (w *writer) bytes32(b []byte) *writer { return w.u32(uint32(len(b))).raw(b) }
func (w *writer) strs(all []string) *writer {
	w.u16(len(all))
	for _, s := range all {
		w.str(s)
	}
	return w
}

// frame: one message without what the connection puts around it.
type frame struct {
	kind int
	body []byte
}

func (f frame) String() string { return fmt.Sprintf("%d (%d bytes)", f.kind, len(f.body)) }

func newFrame(kind int, write func(w *writer)) frame {
	w := &writer{}
	if write != nil {
		write(w)
	}
	return frame{kind, w.b}
}

// The server refuses larger encrypted messages.
const maxBody = 0x7800

func (f frame) check() error {
	if len(f.body) > maxBody {
		return errors.New("too long for one Viber message")
	}
	return nil
}

// Tokens, the ids of messages, count milliseconds from here, in all but
// their lowest 22 bits.
const tokenEpoch = 0x4400000000

// acceptedAt: when the server took what has this token. The time beside it
// is often that of the delivery, much later when this computer was off.
func acceptedAt(token, stated int64) int64 {
	t := int64(uint64(token)>>22) + tokenEpoch
	if t <= stated && t >= stated-90*24*3600*1000 {
		return t
	}
	return stated
}
