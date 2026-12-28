package httpapi

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"regexp"
	"strconv"

	"github.com/lpdink/wing-agent/gateway/internal/media"
)

type UploadKind string

const (
	UploadMedia UploadKind = "media"
	UploadFile  UploadKind = "file"
)

type Upload struct {
	Kind      UploadKind
	SessionID string
	Name      *string
}

type UploadLimit struct {
	MaxBytes int64
	TooLarge func(declared, limit int64) string
}

type FileRef struct {
	Name  string  `json:"name"`
	Path  *string `json:"path"`
	Bytes int64   `json:"bytes"`
}

// SessionFiles resolves sessions without hydrating them. PreflightUpload checks
// existence and filename, then provides the current limit before any body read.
// Upload methods recheck eligibility before committing. ResolveMediaSession
// resolves session existence and archive status before any storage lookup by ID.
type SessionFiles interface {
	PreflightUpload(context.Context, Upload) (UploadLimit, error)
	UploadMedia(context.Context, Upload, []byte) (MediaRef, error)
	UploadFile(context.Context, Upload, []byte) (FileRef, error)
	ResolveMediaSession(context.Context, string) (MediaReader, error)
}

// MediaReader is bound to a resolved session. It returns nil for a missing object.
type MediaReader func(context.Context, MediaID) ([]byte, error)

type MediaID struct{ value string }

func (id MediaID) String() string { return id.value }

func (s *Server) upload(kind UploadKind) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		query := ParseQuery(r.URL.RawQuery)
		id := LastQueryValue(query, "session_id")
		if id == nil {
			closeUnreadUpload(w, r)
			WriteError(w, required("session_id"))
			return
		}
		request := Upload{Kind: kind, SessionID: *id, Name: LastQueryValue(query, "name")}
		files := s.options.SessionFiles
		limit, err := files.PreflightUpload(r.Context(), request)
		if err != nil {
			closeUnreadUpload(w, r)
			WriteError(w, err)
			return
		}
		data, err := readUpload(w, r, limit)
		if err != nil {
			WriteError(w, err)
			return
		}
		if kind == UploadFile {
			file, err := files.UploadFile(r.Context(), request, data)
			if err != nil {
				WriteError(w, err)
				return
			}
			WriteJSON(w, 200, struct {
				OK
				File FileRef `json:"file"`
			}{OK{true}, file})
			return
		}
		media, err := files.UploadMedia(r.Context(), request, data)
		if err != nil {
			WriteError(w, err)
			return
		}
		if observe := s.options.OnMediaUpload; observe != nil {
			observe(int64(len(data)))
		}
		WriteJSON(w, 200, struct {
			OK
			Media MediaRef `json:"media"`
		}{OK{true}, media})
	}
}

func closeUnreadUpload(w http.ResponseWriter, r *http.Request) {
	// HTTP/1.x normally drains a small request body before sending a response.
	// The upload preflight must respond even when the client withholds that body.
	if r.ProtoMajor == 1 && r.ContentLength != 0 {
		w.Header().Set("Connection", "close")
	}
}

func readUpload(w http.ResponseWriter, r *http.Request, limit UploadLimit) ([]byte, error) {
	if limit.MaxBytes <= 0 {
		closeUnreadUpload(w, r)
		return nil, errors.New("invalid upload limit")
	}
	tooLarge := func(declared int64) error {
		detail := fmt.Sprintf("upload too large: %d bytes exceeds the %d byte limit", declared, limit.MaxBytes)
		if limit.TooLarge != nil {
			detail = limit.TooLarge(declared, limit.MaxBytes)
		}
		return &Error{Status: 400, Detail: detail}
	}
	if r.ContentLength > limit.MaxBytes {
		closeUnreadUpload(w, r)
		return nil, tooLarge(r.ContentLength)
	}
	data, err := io.ReadAll(http.MaxBytesReader(limitWriter(w), r.Body, limit.MaxBytes))
	if err != nil {
		var size *http.MaxBytesError
		if errors.As(err, &size) {
			return nil, tooLarge(size.Limit + 1)
		}
		return nil, &Error{Status: 400, Detail: "There was an error parsing the body"}
	}
	return data, nil
}

var mediaIDPattern = regexp.MustCompile(`^[0-9a-f]{64}$`)

func (s *Server) readMedia(w http.ResponseWriter, r *http.Request) {
	query := ParseQuery(r.URL.RawQuery)
	sessionID, mediaID := LastQueryValue(query, "session_id"), LastQueryValue(query, "media_id")
	if sessionID == nil {
		WriteError(w, required("session_id"))
		return
	}
	if mediaID == nil {
		WriteError(w, required("media_id"))
		return
	}
	read, err := s.options.SessionFiles.ResolveMediaSession(r.Context(), *sessionID)
	if err != nil {
		WriteError(w, err)
		return
	}
	id := *mediaID
	if !mediaIDPattern.MatchString(id) {
		WriteError(w, &Error{Status: 404, Detail: "media not found"})
		return
	}
	data, err := read(r.Context(), MediaID{id})
	if err != nil {
		WriteError(w, err)
		return
	}
	if data == nil {
		WriteError(w, &Error{Status: 404, Detail: "media not found"})
		return
	}
	mime := media.SniffImageMIME(data)
	if mime == "" {
		mime = "application/octet-stream"
	}
	h := w.Header()
	h.Set("Content-Type", mime)
	h.Set("Content-Length", strconv.Itoa(len(data)))
	h.Set("Cache-Control", "private, max-age=31536000, immutable")
	h.Set("X-Content-Type-Options", "nosniff")
	h.Set("ETag", `"`+id+`"`)
	_, _ = w.Write(data)
}
