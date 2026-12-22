// WhatsApp messages as the protocol's text and media (docs/PROTOCOL.md).
package main

import (
	"fmt"
	"strings"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"google.golang.org/protobuf/reflect/protoreflect"
)

// The message's own content when it comes wrapped (view once, ephemeral,
// document with caption, edits…).
func unwrap(m *waE2E.Message) *waE2E.Message {
	for i := 0; m != nil && i < 5; i++ {
		switch {
		case m.GetEphemeralMessage().GetMessage() != nil:
			m = m.GetEphemeralMessage().GetMessage()
		case m.GetViewOnceMessage().GetMessage() != nil:
			m = m.GetViewOnceMessage().GetMessage()
		case m.GetViewOnceMessageV2().GetMessage() != nil:
			m = m.GetViewOnceMessageV2().GetMessage()
		case m.GetViewOnceMessageV2Extension().GetMessage() != nil:
			m = m.GetViewOnceMessageV2Extension().GetMessage()
		case m.GetDocumentWithCaptionMessage().GetMessage() != nil:
			m = m.GetDocumentWithCaptionMessage().GetMessage()
		case m.GetEditedMessage().GetMessage() != nil:
			m = m.GetEditedMessage().GetMessage()
		case m.GetAssociatedChildMessage().GetMessage() != nil:
			m = m.GetAssociatedChildMessage().GetMessage()
		case m.GetPollCreationMessageV4().GetMessage() != nil:
			m = m.GetPollCreationMessageV4().GetMessage()
		default:
			return m
		}
	}
	return m
}

// copyOf: the message this one is only another version of ("" = none): the
// HD version of a photo or video, or a photo's moving one, sent after it.
func copyOf(m *waE2E.Message) string {
	child := m.GetAssociatedChildMessage()
	if child == nil {
		return ""
	}
	as := m.GetMessageContextInfo().GetMessageAssociation()
	if as == nil {
		as = child.GetMessage().GetMessageContextInfo().GetMessageAssociation()
	}
	t := as.GetAssociationType()
	if t != waE2E.MessageAssociation_MOTION_PHOTO && !strings.HasSuffix(t.String(), "_DUAL_UPLOAD") {
		return ""
	}
	return as.GetParentMessageKey().GetID()
}

// viewOnce: made to be seen once.
func viewOnce(m *waE2E.Message) bool {
	if m.GetEphemeralMessage().GetMessage() != nil {
		m = m.GetEphemeralMessage().GetMessage()
	}
	in := unwrap(m)
	return m.GetViewOnceMessage() != nil || m.GetViewOnceMessageV2() != nil || m.GetViewOnceMessageV2Extension() != nil ||
		in.GetImageMessage().GetViewOnce() || in.GetVideoMessage().GetViewOnce() || in.GetAudioMessage().GetViewOnce()
}

// pollOf: the poll a message asks, or nil.
func pollOf(m *waE2E.Message) *waE2E.PollCreationMessage {
	m = unwrap(m)
	for _, p := range []*waE2E.PollCreationMessage{m.GetPollCreationMessage(), m.GetPollCreationMessageV2(),
		m.GetPollCreationMessageV3(), m.GetPollCreationMessageV5(), m.GetPollCreationMessageV6()} {
		if p != nil {
			return p
		}
	}
	return nil
}

// kindNames: what a message is made of (names only, nothing of what it
// says), for the log.
func kindNames(m *waE2E.Message) string {
	var out []string
	unwrap(m).ProtoReflect().Range(func(f protoreflect.FieldDescriptor, _ protoreflect.Value) bool {
		out = append(out, string(f.Name()))
		return true
	})
	if len(out) == 0 {
		return "nothing"
	}
	return strings.Join(out, ", ")
}

func count(n uint32, one string) string {
	if n == 1 {
		return "1 " + one
	}
	return fmt.Sprintf("%d %ss", n, one)
}

// The words of a business message: a title and the text.
func titled(title, body string) string {
	if s := strings.TrimSpace(title + "\n" + body); s != "" {
		return s
	}
	return unknownText
}

// forwardOf: whether the message was forwarded, and from which WhatsApp
// channel when it came from one (its name and address; WhatsApp keeps a
// forward's sender hidden).
func forwardOf(m *waE2E.Message) (bool, string, string) {
	m = unwrap(m)
	for _, c := range []*waE2E.ContextInfo{
		m.GetExtendedTextMessage().GetContextInfo(), m.GetImageMessage().GetContextInfo(),
		m.GetVideoMessage().GetContextInfo(), m.GetAudioMessage().GetContextInfo(),
		m.GetStickerMessage().GetContextInfo(), m.GetDocumentMessage().GetContextInfo(),
		m.GetLocationMessage().GetContextInfo(), m.GetContactMessage().GetContextInfo(),
		m.GetAlbumMessage().GetContextInfo(),
	} {
		if c.GetIsForwarded() {
			n := c.GetForwardedNewsletterMessageInfo()
			return true, n.GetNewsletterName(), n.GetNewsletterJID()
		}
	}
	return false, "", ""
}

// What the message answers: its id, its sender and the quoted message.
func replyOf(m *waE2E.Message) *waE2E.ContextInfo {
	m = unwrap(m)
	for _, c := range []*waE2E.ContextInfo{
		m.GetExtendedTextMessage().GetContextInfo(), m.GetImageMessage().GetContextInfo(),
		m.GetVideoMessage().GetContextInfo(), m.GetAudioMessage().GetContextInfo(),
		m.GetStickerMessage().GetContextInfo(), m.GetDocumentMessage().GetContextInfo(),
		m.GetLocationMessage().GetContextInfo(), m.GetContactMessage().GetContextInfo(),
		m.GetAlbumMessage().GetContextInfo(),
	} {
		if c.GetStanzaID() != "" {
			return c
		}
	}
	return nil
}

// A message that is no message of its own: a reaction, an edit, a delete,
// key exchange… (handled elsewhere or not shown).
func isControl(m *waE2E.Message) bool {
	if m.GetReactionMessage() != nil || m.GetProtocolMessage() != nil {
		return true
	}
	// a key for the group and nothing else
	return text(m) == unknownText && kindOf(m) == "" && m.GetSenderKeyDistributionMessage() != nil
}

const unknownText = "[a message this app can't show yet]"

// The text shown: the message, or the caption, or a label for the rest.
func text(m *waE2E.Message) string {
	if viewOnce(m) {
		what := map[string]string{"photo": "photo", "video": "video", "gif": "video", "voice": "voice message", "audio": "voice message"}[kindOf(m)]
		if what == "" {
			return "[view once message: only on your phone]"
		}
		m = unwrap(m)
		return strings.TrimSpace("[view once " + what + "] " + m.GetImageMessage().GetCaption() + m.GetVideoMessage().GetCaption())
	}
	m = unwrap(m)
	switch {
	case m.GetConversation() != "":
		return m.GetConversation()
	case m.GetExtendedTextMessage() != nil:
		return m.GetExtendedTextMessage().GetText()
	case m.GetImageMessage() != nil:
		return m.GetImageMessage().GetCaption()
	case m.GetVideoMessage() != nil:
		return m.GetVideoMessage().GetCaption()
	case m.GetStickerMessage() != nil, m.GetAudioMessage() != nil:
		return ""
	case m.GetDocumentMessage() != nil:
		d := m.GetDocumentMessage()
		s := "📎 " + d.GetFileName()
		if d.GetCaption() != "" {
			s += "\n" + d.GetCaption()
		}
		return s
	case m.GetLocationMessage() != nil:
		l := m.GetLocationMessage()
		s := "📍 " + strings.TrimSpace(l.GetName()+" "+l.GetAddress())
		if strings.TrimSpace(s) == "📍" {
			s = "📍 location"
		}
		return s
	case m.GetLiveLocationMessage() != nil:
		return "📍 live location"
	case m.GetContactMessage() != nil:
		return "👤 " + m.GetContactMessage().GetDisplayName()
	case m.GetContactsArrayMessage() != nil:
		return "👤 " + m.GetContactsArrayMessage().GetDisplayName()
	case pollOf(m) != nil:
		return "📊 " + pollOf(m).GetName()
	case m.GetPollUpdateMessage() != nil:
		return "📊 voted"
	case m.GetCall() != nil:
		return "📞 call"
	case m.GetAlbumMessage() != nil:
		// its photos and videos follow as messages of their own
		var in []string
		if n := m.GetAlbumMessage().GetExpectedImageCount(); n > 0 {
			in = append(in, count(n, "photo"))
		}
		if n := m.GetAlbumMessage().GetExpectedVideoCount(); n > 0 {
			in = append(in, count(n, "video"))
		}
		return strings.TrimSuffix("🖼 album: "+strings.Join(in, ", "), ": ")
	case m.GetSecretEncryptedMessage().GetSecretEncType() == waE2E.SecretEncryptedMessage_MESSAGE_EDIT:
		// (one that could be read changed its message instead)
		return "[changed a message: the new text is only on your phone]"
	case m.GetPlaceholderMessage() != nil:
		return "[this message is only on your phone]"
	case m.GetEventMessage() != nil:
		return "📅 " + m.GetEventMessage().GetName()
	case m.GetGroupInviteMessage() != nil:
		return "👥 invitation to " + m.GetGroupInviteMessage().GetGroupName()
	case m.GetPinInChatMessage() != nil:
		return "📌 pinned a message"
	case m.GetInteractiveMessage() != nil:
		return titled(m.GetInteractiveMessage().GetHeader().GetTitle(), m.GetInteractiveMessage().GetBody().GetText())
	case m.GetButtonsMessage() != nil:
		return titled(m.GetButtonsMessage().GetText(), m.GetButtonsMessage().GetContentText())
	case m.GetListMessage() != nil:
		return titled(m.GetListMessage().GetTitle(), m.GetListMessage().GetDescription())
	case m.GetTemplateMessage() != nil:
		t := m.GetTemplateMessage().GetHydratedTemplate()
		return titled(t.GetHydratedTitleText(), t.GetHydratedContentText())
	case m.GetButtonsResponseMessage() != nil:
		return titled("", m.GetButtonsResponseMessage().GetSelectedDisplayText())
	case m.GetListResponseMessage() != nil:
		return titled("", m.GetListResponseMessage().GetTitle())
	case m.GetTemplateButtonReplyMessage() != nil:
		return titled("", m.GetTemplateButtonReplyMessage().GetSelectedDisplayText())
	}
	return unknownText
}

// "photo", "video", "gif", "round", "sticker", "voice", "audio" or "".
func kindOf(m *waE2E.Message) string {
	m = unwrap(m)
	switch {
	case m.GetImageMessage() != nil:
		return "photo"
	case m.GetVideoMessage() != nil:
		if m.GetVideoMessage().GetGifPlayback() {
			return "gif"
		}
		return "video"
	case m.GetPtvMessage() != nil:
		return "round"
	case m.GetStickerMessage() != nil:
		return "sticker"
	case m.GetAudioMessage() != nil:
		if m.GetAudioMessage().GetPTT() {
			return "voice"
		}
		return "audio"
	}
	return ""
}

// File ids: "m:<chat>|<id>" the media itself, "t:<chat>|<id>" its small
// preview, "p:<jid>" a profile picture.
func mediaID(prefix, chat, id string) string { return prefix + ":" + chat + "|" + id }

// The `media` object of a message, or nil.
func mediaOf(r msgRow) map[string]any {
	m := unwrap(r.msg)
	// seen already, or for the phone only: nothing to fetch
	if viewOnce(r.msg) && len(m.GetImageMessage().GetMediaKey())+len(m.GetVideoMessage().GetMediaKey())+len(m.GetAudioMessage().GetMediaKey()) == 0 {
		return nil
	}
	full, thumb := mediaID("m", r.chat, r.id), mediaID("t", r.chat, r.id)
	switch kindOf(r.msg) {
	case "photo":
		i := m.GetImageMessage()
		return map[string]any{"kind": "photo", "file": full, "w": i.GetWidth(), "h": i.GetHeight()}
	case "sticker":
		s := m.GetStickerMessage()
		w, h := s.GetWidth(), s.GetHeight()
		if w == 0 || h == 0 {
			w, h = 512, 512
		}
		return map[string]any{"kind": "sticker", "file": full, "w": w, "h": h}
	case "gif":
		v := m.GetVideoMessage()
		md := map[string]any{"kind": "gif", "file": "", "w": v.GetWidth(), "h": v.GetHeight(),
			"anim": map[string]any{"file": full, "format": "mp4"}}
		if len(v.GetJPEGThumbnail()) > 0 {
			md["file"] = thumb
		}
		return md
	case "video", "round":
		v := m.GetVideoMessage()
		if v == nil {
			v = m.GetPtvMessage()
		}
		md := map[string]any{"kind": kindOf(r.msg), "file": "", "w": v.GetWidth(), "h": v.GetHeight(),
			"play": map[string]any{"file": full, "duration": v.GetSeconds(), "size": v.GetFileLength()}}
		if len(v.GetJPEGThumbnail()) > 0 {
			md["file"] = thumb
		}
		return md
	case "voice", "audio":
		a := m.GetAudioMessage()
		return map[string]any{"kind": kindOf(r.msg), "file": "", "w": 0, "h": 0,
			"play": map[string]any{"file": full, "duration": a.GetSeconds(), "size": a.GetFileLength()}}
	}
	return nil
}

// The part of a message that can be downloaded, and a file name ending.
func downloadable(m *waE2E.Message) (any, string) {
	m = unwrap(m)
	switch {
	case m.GetImageMessage() != nil:
		return m.GetImageMessage(), ext(m.GetImageMessage().GetMimetype(), ".jpg")
	case m.GetVideoMessage() != nil:
		return m.GetVideoMessage(), ext(m.GetVideoMessage().GetMimetype(), ".mp4")
	case m.GetPtvMessage() != nil:
		return m.GetPtvMessage(), ".mp4"
	case m.GetStickerMessage() != nil:
		return m.GetStickerMessage(), ".webp"
	case m.GetAudioMessage() != nil:
		return m.GetAudioMessage(), ext(m.GetAudioMessage().GetMimetype(), ".ogg")
	case m.GetDocumentMessage() != nil:
		return m.GetDocumentMessage(), ext(m.GetDocumentMessage().GetMimetype(), ".bin")
	}
	return nil, ""
}

func thumbnail(m *waE2E.Message) []byte {
	m = unwrap(m)
	for _, t := range [][]byte{m.GetVideoMessage().GetJPEGThumbnail(), m.GetPtvMessage().GetJPEGThumbnail(),
		m.GetImageMessage().GetJPEGThumbnail(), m.GetDocumentMessage().GetJPEGThumbnail()} {
		if len(t) > 0 {
			return t
		}
	}
	return nil
}

func ext(mime, def string) string {
	mime = strings.TrimSpace(strings.SplitN(mime, ";", 2)[0])
	switch mime {
	case "image/jpeg":
		return ".jpg"
	case "image/png":
		return ".png"
	case "image/webp":
		return ".webp"
	case "image/gif":
		return ".gif"
	case "video/mp4":
		return ".mp4"
	case "audio/ogg":
		return ".ogg"
	case "audio/mpeg":
		return ".mp3"
	case "audio/mp4", "audio/aac":
		return ".m4a"
	case "application/pdf":
		return ".pdf"
	}
	return def
}

// A caption changed in a media message (for editing it).
func withCaption(m *waE2E.Message, caption string) bool {
	m = unwrap(m)
	switch {
	case m.GetImageMessage() != nil:
		m.GetImageMessage().Caption = &caption
	case m.GetVideoMessage() != nil:
		m.GetVideoMessage().Caption = &caption
	case m.GetDocumentMessage() != nil:
		m.GetDocumentMessage().Caption = &caption
	default:
		return false
	}
	return true
}
