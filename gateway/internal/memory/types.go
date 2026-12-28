// Package memory stores shared notes and searchable evidence from file sessions.
package memory

import (
	"errors"
	"fmt"
	"regexp"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

const (
	Explicit = "explicit"
	Dream    = "dream"
	Trace    = "trace"

	SummaryLimit   = 240
	ContentLimit   = 8192
	DefaultLimit   = 5
	DefaultOffset  = 0
	LaggingWarning = "轨迹索引尚未追平"
	pausedWarning  = "记忆库中部分轨迹来源已失效并暂停，恢复历史来源或重建轨迹索引后可重新查询。"
	traceDisabled  = "轨迹采集已关闭，查询使用上次索引快照。"
	WriteHint      = "The memory write may have committed. Check by ID or search before retrying."
)

type Error struct {
	Status       int
	Code, Detail string
}

func (e *Error) Error() string { return e.Detail }

var (
	errUnavailable = &Error{503, "", "Memory storage is unavailable."}
	errSchema      = &Error{503, "memory_schema_error", "Incompatible memory database schema. Stop the gateway, back up the entire memory database directory, then move the old database and its sidecars out of that directory before starting the gateway again."}
	errNotFound    = &Error{404, "", "Memory not found."}
	errReadOnly    = &Error{409, "memory_trace_read_only", "This trace comes from session history and is read-only. Create a note to add or correct a conclusion."}
	errConflict    = errors.New("trace coordinates conflict with an existing segment")
)

func invalid(format string, args ...any) error {
	return &Error{400, "", fmt.Sprintf(format, args...)}
}

type Origin struct {
	SessionID string  `json:"session_id"`
	ModelName string  `json:"model_name"`
	Workspace *string `json:"workspace,omitempty"`
}

type Receipt struct {
	ID          int64   `json:"id"`
	Source      string  `json:"source"`
	TS          *string `json:"ts,omitempty"`
	UpdatedAt   *string `json:"updated_at,omitempty"`
	SessionID   *string `json:"session_id,omitempty"`
	Workspace   *string `json:"workspace,omitempty"`
	ModelName   *string `json:"model_name,omitempty"`
	MessageUUID *string `json:"message_uuid,omitempty"`
}

type Detail struct {
	Receipt
	Content  string   `json:"content"`
	Summary  *string  `json:"summary,omitempty"`
	Segment  *int64   `json:"segment,omitempty"`
	Warnings []string `json:"warnings,omitempty"`
}

type Hit struct {
	Receipt
	Summary string `json:"summary"`
}

type Page struct {
	Items      []Hit    `json:"items"`
	NextOffset *int64   `json:"next_offset,omitempty"`
	Warnings   []string `json:"warnings,omitempty"`
}

type Browse struct {
	Text        *string  `json:"text"`
	Sources     []string `json:"sources"`
	SessionID   *string  `json:"session_id"`
	Workspace   *string  `json:"workspace"`
	ModelName   *string  `json:"model_name"`
	MessageUUID *string  `json:"message_uuid"`
	Since       *string  `json:"since"`
	Until       *string  `json:"until"`
	Limit       *int64   `json:"limit"`
	Offset      *int64   `json:"offset"`
}

type Patch struct {
	Summary *string `json:"summary"`
	Content *string `json:"content"`
}

type document struct {
	Detail
	root *string
}

// Keep token boundaries stable for previously indexed text with ASCII separators.
func isSpace(r rune) bool {
	return unicode.IsSpace(r) || r >= 0x1c && r <= 0x1f
}

func trimSpace(s string) string { return strings.TrimFunc(s, isSpace) }

func validText(field, text string, limit int) error {
	if trimSpace(text) == "" || !utf8.ValidString(text) || strings.ContainsRune(text, 0) {
		return invalid("%s must be nonblank UTF-8 text without NUL.", field)
	}
	if limit > 0 && utf8.RuneCountInString(text) > limit {
		return invalid("%s exceeds %d characters. Shorten or split the input.", field, limit)
	}
	return nil
}

func sessionIDValid(id string) bool { return storage.ValidateSessionID(id) == nil }

func validateOrigin(origin Origin) error {
	if !sessionIDValid(origin.SessionID) {
		return invalid("Invalid origin session_id.")
	}
	if err := validText("model_name", origin.ModelName, 0); err != nil {
		return err
	}
	if origin.Workspace != nil {
		return validText("workspace", *origin.Workspace, 0)
	}
	return nil
}

func validateID(id int64) error {
	if id <= 0 {
		return invalid("id must be a positive integer up to 9223372036854775807.")
	}
	return nil
}

func validateNote(summary, content string) error {
	if err := validText("summary", summary, SummaryLimit); err != nil {
		return err
	}
	return validText("content", content, ContentLimit)
}

func stamp() string { return time.Now().UTC().Format("2006-01-02T15:04:05.000000+00:00") }

var isoTime = regexp.MustCompile(`^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2})(:[0-9]{2}(?:[.,][0-9]{1,6})?)?(Z|[+-](?:[01][0-9]|2[0-3])(?::?[0-5][0-9])?)?$`)

func timestamp(text string, historical bool) (*int64, error) {
	parts := isoTime.FindStringSubmatch(text)
	if len(parts) != 0 && (historical || parts[3] != "") {
		clock, zone := parts[2], parts[3]
		if clock == "" {
			clock = ":00"
		}
		if zone == "" {
			if t, err := time.ParseInLocation("2006-01-02T15:04:05", parts[1]+clock, time.Local); err == nil && t.Year() > 0 {
				return new(t.UnixMicro()), nil
			}
		} else {
			switch len(zone) {
			case 3:
				zone += ":00"
			case 5:
				zone = zone[:3] + ":" + zone[3:]
			}
			if t, err := time.Parse(time.RFC3339Nano, parts[1]+clock+zone); err == nil && t.Year() > 0 {
				return new(t.UnixMicro()), nil
			}
		}
	}
	if historical {
		return nil, nil
	}
	return nil, invalid("Use an ISO timestamp with Z or a UTC offset.")
}
