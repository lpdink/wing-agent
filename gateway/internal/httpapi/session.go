package httpapi

import (
	"context"
	"fmt"
	"net/http"
	"regexp"
	"strings"
	"unicode/utf8"
)

// Sessions is the message and event subscription surface. For WS messages
// Client is set, and HTTP messages can hydrate a cold session before admission.
// Subscribe must enqueue replay and initialization as one batch at the same
// commit point as live fanout. Disconnect removes subscriptions by handle.
type Sessions interface {
	Post(context.Context, Message) error
	Subscribe(context.Context, *Client, string, bool) error
	Unsubscribe(context.Context, *Client, string)
	Disconnect(*Client)
}

type MediaRef struct {
	ID     string  `json:"id"`
	MIME   string  `json:"mime"`
	Bytes  int64   `json:"bytes"`
	Width  int     `json:"width"`
	Height int     `json:"height"`
	Name   *string `json:"name"`
}

type Message struct {
	SessionID       string
	Content         string
	RequestID       string
	Media           []MediaRef
	ToolCallID      *string
	OriginSessionID *string
	Client          *Client
}

type sendBody struct {
	SessionID       *string    `json:"session_id"`
	Content         *string    `json:"content"`
	RequestID       *string    `json:"request_id"`
	Media           []MediaRef `json:"media"`
	ToolCallID      *string    `json:"tool_call_id"`
	OriginSessionID *string    `json:"origin_session_id"`
}

func (b sendBody) message(c *Client) Message {
	requestID := ""
	if b.RequestID == nil {
		requestID = randomID()
	} else {
		requestID = *b.RequestID
	}
	return Message{SessionID: *b.SessionID, Content: *b.Content, RequestID: requestID,
		Media: b.Media, ToolCallID: b.ToolCallID, OriginSessionID: b.OriginSessionID, Client: c}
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

func (s *Server) send(w http.ResponseWriter, r *http.Request) {
	var body sendBody
	if err := DecodeJSON(w, r, &body); err != nil {
		WriteError(w, err)
		return
	}
	if body.SessionID == nil {
		WriteError(w, required("session_id"))
		return
	}
	if body.Content == nil {
		WriteError(w, required("content"))
		return
	}
	message := body.message(nil)
	if err := validateRequestID(message.RequestID); err != nil {
		WriteError(w, err)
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
		var body struct {
			SessionID *string `json:"session_id"`
			Replay    bool    `json:"replay"`
		}
		body.Replay = true
		if err := DecodeJSON(w, r, &body); err != nil {
			WriteError(w, err)
			return
		}
		if body.SessionID == nil {
			WriteError(w, required("session_id"))
			return
		}
		id, err := RequireClientID(r)
		if err != nil {
			WriteError(w, err)
			return
		}
		c := s.client(id)
		if subscribe {
			if c == nil {
				WriteError(w, &Error{Status: 400, Detail: "client not connected"})
				return
			}
			if err := s.options.Sessions.Subscribe(r.Context(), c, *body.SessionID, body.Replay); err != nil {
				WriteError(w, err)
				return
			}
		} else if c != nil {
			s.options.Sessions.Unsubscribe(r.Context(), c, *body.SessionID)
		}
		WriteJSON(w, 200, OK{true})
	}
}
