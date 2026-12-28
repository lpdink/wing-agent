// Package wake owns persistent session and timer triggers.
package wake

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const (
	Session = "session"
	Timer   = "timer"

	Active   = "active"
	Done     = "done"
	Canceled = "canceled"
	Failed   = "failed"

	defaultEvents = "done,ask"
)

var (
	ErrInvalid     = errors.New("invalid wake request")
	ErrValidation  = errors.New("invalid wake request body")
	ErrNotFound    = errors.New("not found")
	ErrArchived    = errors.New("session archived")
	ErrCycle       = errors.New("wake cycle")
	ErrClosing     = errors.New("session service is shutting down")
	ErrUnsettled   = errors.New("wake delivery could not be durably settled during shutdown")
	ErrUnavailable = errors.New("wake unavailable")
)

type wakeError struct {
	kind   error
	detail string
}

func (e wakeError) Error() string { return e.detail }
func (e wakeError) Unwrap() error { return e.kind }

func errorf(kind error, format string, args ...any) error {
	return wakeError{kind, fmt.Sprintf(format, args...)}
}

// DB is the connection and transaction surface of internal/sqlite.DB.
// A transaction succeeds only after commit. Callbacks must consume rows inline.
type DB interface {
	WithConn(context.Context, time.Duration, func(*sqlite.Queries) error) error
	WithTx(context.Context, time.Duration, func(*sqlite.Queries) error) error
}

// SessionPorts is implemented by the app's session adapter. All IDs supplied
// after ResolveSession are canonical. ResolveSession and SessionWillRunAgain
// inspect existing state without hydrating or emitting events.
type SessionPorts interface {
	// ResolveSession returns ErrNotFound for a missing or invalid ID and
	// ErrArchived with the canonical storage ID for a session in the archive.
	ResolveSession(ctx context.Context, id string) (canonicalID string, err error)
	// SessionWillRunAgain reports working, waiting or queued input; an unloaded
	// session reports false.
	SessionWillRunAgain(ctx context.Context, id string) (bool, error)
	// Post admits an ordinary user input through the runtime, allowing cold
	// hydration. Success confirms input acceptance. Return ErrClosing when
	// process shutdown rejects admission. Timer wakes pass an empty origin.
	Post(ctx context.Context, id, content, requestID, originID string) error
}

type Options struct {
	// Clock must be safe for concurrent use. Its location is used for local ISO
	// times and daily timers. The default is the host-local time.Now.
	Clock  func() time.Time
	Logger *slog.Logger
}

// TurnResult carries a live turn_result after the source publishes its new
// run state. WillRunAgain captures queued/successor work at that commit even
// if it finishes before the dispatcher reads the current state.
type TurnResult struct {
	SessionID    string
	RequestID    string
	Subtype      string
	NumTurns     int
	DurationMS   int64
	Result       string
	WillRunAgain bool
}

type Ask struct {
	SessionID  string
	ToolCallID string
	Questions  []Question
}

type Question struct {
	ID       string   `json:"id"`
	Header   string   `json:"header"`
	Question string   `json:"question"`
	Options  []Option `json:"options"`
}

type Option struct {
	Label string `json:"label"`
}

// Registration is validated transport input for the trigger service.
type Registration struct {
	Kind, TargetSessionID                   string
	SourceSessionID, OnEvents, Spec, Prompt *string
	Times                                   *int64
	CycleGuard                              bool
}

type Registered struct {
	Trigger Trigger
	Created bool
}

// Trigger is the persisted trigger state in epoch milliseconds.
type Trigger struct {
	ID              int64
	Kind            string
	TargetSessionID string
	SourceSessionID *string
	OnEvents        string
	Spec            *string
	NextFireAtMS    *int64
	RemainingDone   *int64
	Prompt          *string
	State           string
	FireCount       int64
	LastFireAtMS    *int64
	LastError       *string
	CreatedAtMS     int64
	CreatedBy       *string
}

func value[T any](p *T) T {
	if p != nil {
		return *p
	}
	var zero T
	return zero
}
