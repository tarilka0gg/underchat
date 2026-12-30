// Ciphers. Ported from Nova (MIT, see NOTICE).
package main

import (
	"crypto/ecdh"
	"crypto/hmac"
	"crypto/md5"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"errors"
	"io"

	"golang.org/x/crypto/salsa20"
	"golang.org/x/crypto/salsa20/salsa"
)

var errDecrypt = errors.New("this computer has no key for it")

func random(n int) []byte {
	b := make([]byte, n)
	_, _ = rand.Read(b)
	return b
}

func hash(parts ...[]byte) []byte {
	h := sha256.New()
	for _, p := range parts {
		h.Write(p)
	}
	return h.Sum(nil)
}

func mac(key []byte, parts ...[]byte) []byte {
	h := hmac.New(sha256.New, key)
	for _, p := range parts {
		h.Write(p)
	}
	return h.Sum(nil)
}

// salsa encrypts or decrypts: it is its own inverse.
func salsaXOR(key []byte, nonce uint64, in []byte) []byte {
	out := make([]byte, len(in))
	salsa20.XORKeyStream(out, in, binary.LittleEndian.AppendUint64(nil, nonce), (*[32]byte)(key))
	return out
}

// keyPair: an X25519 key.
type keyPair struct{ private, public []byte }

func pairOf(private []byte) (keyPair, error) {
	k, err := ecdh.X25519().NewPrivateKey(private)
	if err != nil {
		return keyPair{}, errDecrypt
	}
	return keyPair{private, k.PublicKey().Bytes()}, nil
}

func newPair() keyPair {
	k, err := pairOf(random(32))
	if err != nil {
		panic(err) // never: 32 bytes are always a key
	}
	return k
}

func (k keyPair) agree(peer []byte) ([]byte, error) {
	own, err := ecdh.X25519().NewPrivateKey(k.private)
	if err != nil {
		return nil, errDecrypt
	}
	theirs, err := ecdh.X25519().NewPublicKey(peer)
	if err != nil {
		return nil, errDecrypt
	}
	secret, err := own.ECDH(theirs)
	if err != nil {
		return nil, errDecrypt
	}
	return secret, nil
}

// sealed: an encrypted part of a message and its proof.
type sealed struct{ text, tag []byte }

// noPart stands for an optional part that is not there.
var noPart = sealed{[]byte{}, make([]byte, 16)}

// The nonce of everything encrypted for one person: "data". Their message
// keys are never used twice.
const dataNonce = 0x64617461

func seal(key, plain []byte, nonce uint64) sealed {
	seed := hash(key)
	text := salsaXOR(mac(seed, []byte("key")), nonce, plain)
	return sealed{text, mac(mac(seed, []byte("sig")), text)[:16]}
}

func (s sealed) open(key []byte, nonce uint64) ([]byte, error) {
	seed := hash(key)
	if !hmac.Equal(s.tag, mac(mac(seed, []byte("sig")), s.text)[:16]) {
		return nil, errDecrypt
	}
	return salsaXOR(mac(seed, []byte("key")), nonce, s.text), nil
}

// mediaKey opens one uploaded file; digest proves it is the one meant.
type mediaKey struct {
	key, digest []byte
	flags       int32
}

func (k *mediaKey) usable() bool { return k != nil && k.flags&1 != 0 }

func (k *mediaKey) encode() string {
	return base64.StdEncoding.EncodeToString((&writer{}).i32(k.flags).raw(k.key).raw(k.digest).b)
}

func decodeMediaKey(s string) *mediaKey {
	b, err := base64.StdEncoding.DecodeString(s)
	if err != nil {
		return nil
	}
	r := reader{b: b}
	k := &mediaKey{flags: r.i32(), key: r.raw(16), digest: r.raw(16)}
	if r.err != nil || !k.usable() {
		return nil
	}
	return k
}

var fileNonce = [8]byte{'r', 'e', 'f', 'f', 'u', 'b', 0, 0}

// fileXOR runs a file through the cipher piece by piece, and gives the
// digest of its encrypted side.
func fileXOR(key []byte, in io.Reader, out io.Writer, encrypted bool) ([]byte, error) {
	seed := hash(key)
	stream := (*[32]byte)(mac(seed, []byte("key")))
	proof := hmac.New(sha256.New, mac(seed, []byte("sig")))
	var counter [16]byte
	copy(counter[:], fileNonce[:])
	from, to := make([]byte, 64<<10), make([]byte, 64<<10)
	for block := uint64(0); ; block += 64 << 10 / 64 {
		n, err := io.ReadFull(in, from)
		if n > 0 {
			binary.LittleEndian.PutUint64(counter[8:], block)
			salsa.XORKeyStream(to[:n], from[:n], &counter, stream)
			if encrypted {
				proof.Write(from[:n])
			} else {
				proof.Write(to[:n])
			}
			if _, err := out.Write(to[:n]); err != nil {
				return nil, err
			}
		}
		if err == io.EOF || err == io.ErrUnexpectedEOF {
			return proof.Sum(nil)[:16], nil
		}
		if err != nil {
			return nil, err
		}
	}
}

func encryptFile(in io.Reader, out io.Writer) (*mediaKey, string, error) {
	key, sum := random(16), md5.New()
	digest, err := fileXOR(key, in, io.MultiWriter(out, sum), false)
	return &mediaKey{key, digest, 1}, base64.StdEncoding.EncodeToString(sum.Sum(nil)), err
}

func decryptFile(in io.Reader, out io.Writer, k *mediaKey) error {
	digest, err := fileXOR(k.key, in, out, true)
	if err == nil && !hmac.Equal(digest, k.digest) {
		err = errors.New("the file is damaged or was replaced")
	}
	return err
}
