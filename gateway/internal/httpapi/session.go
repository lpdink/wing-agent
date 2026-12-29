package httpapi

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"regexp"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

// Sessions is the message and event subscription surface. For WS messages
// Client is set, and HTTP messages can hydrate a cold session before admission.
// Subscribe must enqueue replay and initialization as one batch at the same
// commit point as live fanout. Subscriptions end with the client context.
type Sessions interface {
	Post(context.Context, Message) error
	// CheckMessageSession reports lookup errors before an HTTP send is rejected
	// for an invalid request ID. It must not mutate session state.
	CheckMessageSession(context.Context, string) error
	Subscribe(context.Context, *Client, string, bool, []string) error
	Unsubscribe(context.Context, *Client, string)
}

type MediaRef struct {
	ID     string  `json:"id"`
	MIME   string  `json:"mime"`
	Bytes  int64   `json:"bytes"`
	Width  int64   `json:"width"`
	Height int64   `json:"height"`
	Name   *string `json:"name"`
}

type Message struct {
	SessionID       string
	Content         string
	RequestID       string
	Media           []conversation.MediaRef
	ToolCallID      *string
	OriginSessionID *string
	Client          *Client
	ScopedTools     []ScopedToolSpec
}

type sendBody struct {
	SessionID       *string       `json:"session_id"`
	Content         *string       `json:"content"`
	RequestID       *string       `json:"request_id"`
	Media           []*mediaInput `json:"media"`
	ToolCallID      *string       `json:"tool_call_id"`
	OriginSessionID *string       `json:"origin_session_id"`
}

type mediaInput struct {
	ID     *string       `json:"id"`
	MIME   *string       `json:"mime"`
	Bytes  *mediaInteger `json:"bytes"`
	Width  *mediaInteger `json:"width"`
	Height *mediaInteger `json:"height"`
	Name   *string       `json:"name"`
}

func (b sendBody) message(c *Client) (Message, error) {
	var media []conversation.MediaRef
	if b.Media != nil {
		media = make([]conversation.MediaRef, 0, len(b.Media))
	}
	for _, ref := range b.Media {
		if ref == nil || ref.ID == nil || ref.MIME == nil || ref.Bytes == nil || ref.Width == nil || ref.Height == nil {
			return Message{}, &Error{Status: 422, Detail: "media entries require id, mime, bytes, width and height"}
		}
		if ref.Name != nil && utf8.RuneCountInString(*ref.Name) > 255 {
			return Message{}, &Error{Status: 422, Detail: "media name must have at most 255 characters"}
		}
		media = append(media, conversation.MediaRef{ID: *ref.ID, MIME: *ref.MIME, Bytes: int64(*ref.Bytes), Width: int64(*ref.Width), Height: int64(*ref.Height), Name: ref.Name})
	}
	requestID := ""
	if b.RequestID == nil {
		requestID = randomID()
	} else {
		requestID = *b.RequestID
	}
	return Message{SessionID: *b.SessionID, Content: *b.Content, RequestID: requestID,
		Media: media, ToolCallID: b.ToolCallID, OriginSessionID: b.OriginSessionID, Client: c}, nil
}

var requestIDPattern = regexp.MustCompile(`^[A-Za-z0-9_-]{1,64}$`)

func validateRequestID(id string) error {
	if !requestIDPattern.MatchString(id) {
		return &Error{Status: 400, Detail: "request_id must be 1–64 ASCII letters, digits, underscores or hyphens"}
	}
	return nil
}

func ValidateSessionID(id, field string) error {
	if id == "" || len(id) > 128 || !utf8.ValidString(id) || strings.HasPrefix(id, ".") ||
		strings.Contains(id, "..") || strings.ContainsAny(id, `/\`) ||
		strings.ContainsFunc(id, func(r rune) bool { return r < 0x20 || r == 0x7f }) {
		return &Error{Status: 400, Detail: fmt.Sprintf("invalid %s: %q (expect non-empty UTF-8 encodable id, ≤ 128 bytes, no path separator / '..' / control char / leading '.')", field, id)}
	}
	return nil
}

func unicodeError(path string) *Error {
	return &Error{Status: 400, Detail: path + " must be UTF-8 encodable (lone surrogates are not valid UTF-8)"}
}

func messageUnicodeError(field string) *Error {
	if field == "content" {
		field = "message content"
	}
	return unicodeError(field)
}

func decodeSendBody(fields map[string]json.RawMessage) (sendBody, error) {
	var body sendBody
	var issues validationIssues
	issues.decode(fields["session_id"], true, invalidString, &body.SessionID)
	issues.decode(fields["content"], true, invalidString, &body.Content)
	issues.decode(fields["request_id"], false, invalidString, &body.RequestID)
	var media []json.RawMessage
	issues.decode(fields["media"], false, "Input should be a valid list", &media)
	if media != nil {
		body.Media = make([]*mediaInput, 0, len(media))
		for _, raw := range media {
			var ref map[string]json.RawMessage
			issues.decode(raw, true, "Input should be a valid dictionary or instance of MediaRef", &ref)
			if ref == nil {
				continue
			}
			var entry mediaInput
			issues.decode(ref["id"], true, invalidString, &entry.ID)
			issues.decode(ref["mime"], true, invalidString, &entry.MIME)
			entry.Bytes = issues.mediaInteger(ref["bytes"])
			entry.Width = issues.mediaInteger(ref["width"])
			entry.Height = issues.mediaInteger(ref["height"])
			issues.decode(ref["name"], false, invalidString, &entry.Name)
			if entry.Name != nil && utf8.RuneCountInString(*entry.Name) > 255 {
				issues = append(issues, "String should have at most 255 characters")
			}
			body.Media = append(body.Media, &entry)
		}
	}
	issues.decode(fields["tool_call_id"], false, invalidString, &body.ToolCallID)
	issues.decode(fields["origin_session_id"], false, invalidString, &body.OriginSessionID)
	return body, issues.err()
}

func (s *Server) send(w http.ResponseWriter, r *http.Request) {
	payload, err := readRequestBody(w, r)
	if err != nil {
		WriteError(w, err)
		return
	}
	fields, err := payload.fields()
	if err != nil {
		WriteError(w, err)
		return
	}
	if fields["scoped_tools"] != nil {
		WriteError(w, &Error{Status: http.StatusBadRequest, Detail: "scoped_tools requires a WebSocket prompt"})
		return
	}
	body, err := decodeSendBody(fields)
	if err != nil {
		WriteError(w, err)
		return
	}
	message, err := body.message(nil)
	if err != nil {
		WriteError(w, err)
		return
	}
	if inputErr := validateRequestID(message.RequestID); inputErr != nil {
		if err := s.options.Sessions.CheckMessageSession(r.Context(), message.SessionID); err != nil {
			WriteError(w, err)
			return
		}
		WriteError(w, inputErr)
		return
	}
	if field := unicodeField(payload.data, ""); field != "" {
		WriteError(w, messageUnicodeError(field))
		return
	}
	if err := s.options.Sessions.Post(r.Context(), message); err != nil {
		WriteError(w, err)
		return
	}
	WriteJSON(w, 200, struct {
		OK
		RequestID string `json:"request_id"`
	}{OK{true}, message.RequestID})
}

func (s *Server) subscription(subscribe bool) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		body, err := readRequestBody(w, r)
		if err != nil {
			WriteError(w, err)
			return
		}
		id, err := RequireClientID(r)
		if err != nil {
			WriteError(w, err)
			return
		}
		fields, err := body.fields()
		if err != nil {
			WriteError(w, err)
			return
		}
		var sessionID string
		var issues validationIssues
		issues.decode(fields["session_id"], true, invalidString, &sessionID)
		replay := true
		var kinds []string
		if subscribe && fields["replay"] != nil {
			var issue string
			replay, issue = decodeModelBoolean(fields["replay"])
			if issue != "" {
				issues = append(issues, invalidBoolean)
			}
		}
		if subscribe {
			var requested []*string
			issues.decode(fields["kinds"], false, "Input should be a valid list of strings", &requested)
			if requested != nil {
				kinds = make([]string, 0, len(requested))
				for _, name := range requested {
					if name == nil {
						issues = append(issues, invalidString)
					} else {
						kinds = append(kinds, *name)
					}
				}
			}
		}
		if err := issues.err(); err != nil {
			WriteError(w, err)
			return
		}
		if invalidUnicode(fields["session_id"]) {
			WriteError(w, unicodeError("session_id"))
			return
		}
		c := s.Client(id)
		if subscribe {
			if c == nil {
				WriteError(w, &Error{Status: 400, Detail: "client not connected"})
				return
			}
			if err := s.options.Sessions.Subscribe(r.Context(), c, sessionID, replay, kinds); err != nil {
				WriteError(w, err)
				return
			}
		} else if c != nil {
			s.options.Sessions.Unsubscribe(r.Context(), c, sessionID)
		}
		WriteJSON(w, 200, OK{true})
	}
}

func (v *validationIssues) mediaInteger(raw json.RawMessage) *mediaInteger {
	if raw == nil {
		*v = append(*v, fieldRequired)
		return nil
	}
	var n mediaInteger
	if err := n.UnmarshalJSON(raw); err != nil {
		*v = append(*v, err.Error())
		return nil
	}
	return &n
}

// ArchiveRequest is the validated body of POST /api/session/archive.
type ArchiveRequest struct {
	SessionID string
	Archived  bool
}

func DecodeArchiveRequest(w http.ResponseWriter, r *http.Request) (ArchiveRequest, error) {
	body, err := readRequestBody(w, r)
	if err != nil {
		return ArchiveRequest{}, err
	}
	fields, err := body.fields()
	if err != nil {
		return ArchiveRequest{}, err
	}
	request := ArchiveRequest{Archived: true}
	var issues validationIssues
	issues.decode(fields["session_id"], true, invalidString, &request.SessionID)
	if fields["archived"] != nil {
		var issue string
		request.Archived, issue = decodeModelBoolean(fields["archived"])
		if issue != "" {
			issues = append(issues, issue)
		}
	}
	if err := issues.err(); err != nil {
		return ArchiveRequest{}, err
	}
	if invalidUnicode(fields["session_id"]) {
		return ArchiveRequest{}, unicodeError("session_id")
	}
	return request, nil
}
