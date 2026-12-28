// Package logging renders structured gateway records to the daily and console logs.
package logging

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/mattn/go-isatty"
)

const RetentionDays = 7

type Correlation struct {
	SessionID string
	RequestID string
}

type correlationKey struct{}

// WithCorrelation replaces both IDs. Pass an empty request ID for session-only work.
func WithCorrelation(ctx context.Context, ids Correlation) context.Context {
	return context.WithValue(ctx, correlationKey{}, ids)
}

func CorrelationFrom(ctx context.Context) Correlation {
	ids, _ := ctx.Value(correlationKey{}).(Correlation)
	return ids
}

// Event is an established external diagnostic identifier. The actual call site
// is captured independently in slog.Record.PC and rendered as go_source on console.
type Event string

const (
	OpenAIResponseHeaders Event = "wing/provider/openai/provider.py:342"
	OpenAISyncComplete    Event = "wing/provider/openai/provider.py:290"
	TurnRunning           Event = "wing/agent/react_loop.py:308"
	SessionEvicted        Event = "wing/session/manager.py:1023"
)

const eventKey = "wing_event"

func (event Event) Attr() slog.Attr { return slog.String(eventKey, string(event)) }

// Sink owns the open log file. Logger handlers share its rotation, console level and lifetime.
type Sink struct {
	mu      sync.Mutex
	dir     string
	console io.Writer
	color   bool
	level   slog.LevelVar
	now     func() time.Time
	day     string
	file    *os.File
	closed  bool
}

// New prunes stale logs immediately and opens the daily file on the first record.
// A nil console uses stdout. A nil clock uses the local wall clock.
func New(dir string, console io.Writer, level slog.Level, now func() time.Time) (*Sink, error) {
	if now == nil {
		now = time.Now
	}
	if console == nil {
		console = os.Stdout
	}
	if err := os.MkdirAll(dir, 0o777); err != nil {
		return nil, err
	}
	file, _ := console.(*os.File)
	sink := &Sink{dir: dir, console: console, now: now, color: file != nil && isatty.IsTerminal(file.Fd())}
	sink.SetConsoleLevel(level)
	sink.prune(now())
	return sink, nil
}

func (s *Sink) Logger() *slog.Logger { return slog.New(handler{sink: s}) }

// SetConsoleLevel is safe during a hot reload. The daily file always accepts DEBUG.
func (s *Sink) SetConsoleLevel(level slog.Level) { s.level.Set(level) }

// ParseConsoleLevel accepts the gateway's textual levels, with INFO as the fallback.
func ParseConsoleLevel(level string) slog.Level {
	switch strings.ToUpper(level) {
	case "DEBUG":
		return slog.LevelDebug
	case "WARN", "WARNING":
		return slog.LevelWarn
	case "ERROR":
		return slog.LevelError
	case "CRITICAL", "FATAL":
		return slog.LevelError + 4
	default:
		return slog.LevelInfo
	}
}

func (s *Sink) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.closed = true
	if s.file == nil {
		return nil
	}
	err := s.file.Close()
	s.file = nil
	return err
}

type handler struct {
	sink   *Sink
	group  string
	fields string
}

func (h handler) Enabled(_ context.Context, level slog.Level) bool {
	return level >= slog.LevelDebug || level >= h.sink.level.Level()
}

func (h handler) WithAttrs(attrs []slog.Attr) slog.Handler {
	var fields strings.Builder
	fields.WriteString(h.fields)
	for _, attr := range attrs {
		writeAttr(&fields, h.group, attr)
	}
	h.fields = fields.String()
	return h
}

func (h handler) WithGroup(name string) slog.Handler {
	if name != "" {
		h.group += name + "."
	}
	return h
}

func (h handler) Handle(ctx context.Context, record slog.Record) error {
	var fields strings.Builder
	fields.WriteString(h.fields)
	source := goSource(record.PC)
	diagnostic := source
	record.Attrs(func(attr slog.Attr) bool {
		if attr.Key == eventKey && attr.Value.Kind() == slog.KindString {
			switch Event(attr.Value.String()) {
			case OpenAIResponseHeaders, OpenAISyncComplete, TurnRunning, SessionEvicted:
				diagnostic = attr.Value.String()
				return true
			}
		}
		writeAttr(&fields, h.group, attr)
		return true
	})
	ids := CorrelationFrom(ctx)
	var correlation string
	if ids.SessionID != "" || ids.RequestID != "" {
		// Do not trim the ID itself. Whitespace can be part of a valid session ID.
		separator := ""
		if ids.SessionID != "" && ids.RequestID != "" {
			separator = " "
		}
		correlation = oneLine(ids.SessionID) + separator + oneLine(ids.RequestID)
		correlation = "[" + correlation + "] - "
	}
	level := levelName(record.Level)
	s := h.sink
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return os.ErrClosed
	}
	now := s.now().Local()
	line := now.Format("2006-01-02 15:04:05") + " - " + level + " - " + correlation + diagnostic + " - " + strings.ToValidUTF8(record.Message, "�") + fields.String()
	var consoleErr, fileErr error
	if record.Level >= s.level.Level() {
		consoleLine := line
		if diagnostic != source {
			consoleLine += " go_source=" + strconv.Quote(source)
		}
		if s.color {
			consoleLine = colorCode(level) + consoleLine + "\x1b[0m"
		}
		_, consoleErr = io.WriteString(s.console, consoleLine+"\n")
	}
	if record.Level >= slog.LevelDebug {
		fileErr = s.rotate(now)
		if fileErr == nil {
			_, fileErr = s.file.WriteString(line + "\n")
		}
		if fileErr != nil {
			fmt.Fprintf(s.console, "wing: daily log write failed: %v\n", fileErr)
		}
	}
	return errors.Join(consoleErr, fileErr)
}

func writeAttr(out *strings.Builder, group string, attr slog.Attr) {
	value := attr.Value.Resolve()
	if attr.Equal(slog.Attr{}) {
		return
	}
	if value.Kind() == slog.KindGroup {
		if attr.Key != "" {
			group += attr.Key + "."
		}
		for _, child := range value.Group() {
			writeAttr(out, group, child)
		}
		return
	}
	out.WriteString(" " + strconv.QuoteToGraphic(group+attr.Key) + "=" + strconv.QuoteToGraphic(value.String()))
}

var correlationEscapes = strings.NewReplacer("[", `\x5b`, "]", `\x5d`)

func oneLine(text string) string {
	for _, r := range text {
		if r == '[' || r == ']' || r == '"' || r == '\\' || r == utf8.RuneError || !unicode.IsGraphic(r) {
			quoted := strconv.QuoteToGraphic(text)
			return correlationEscapes.Replace(quoted[1 : len(quoted)-1])
		}
	}
	return text
}

func goSource(pc uintptr) string {
	if pc == 0 {
		return "unknown"
	}
	frame, _ := runtime.CallersFrames([]uintptr{pc}).Next()
	path := filepath.ToSlash(frame.File)
	if index := strings.LastIndex(path, "/gateway/"); index >= 0 {
		path = path[index+1:]
	}
	return path + ":" + strconv.Itoa(frame.Line)
}

func levelName(level slog.Level) string {
	switch {
	case level >= slog.LevelError+4:
		return "CRITICAL"
	case level >= slog.LevelError:
		return "ERROR"
	case level >= slog.LevelWarn:
		return "WARNING"
	case level >= slog.LevelInfo:
		return "INFO"
	default:
		return "DEBUG"
	}
}

func colorCode(level string) string {
	switch level {
	case "CRITICAL":
		return "\x1b[91;1m"
	case "ERROR":
		return "\x1b[91m"
	case "WARNING":
		return "\x1b[93m"
	case "INFO":
		return "\x1b[97m"
	default:
		return "\x1b[90m"
	}
}

func (s *Sink) rotate(now time.Time) error {
	day := now.Format(time.DateOnly)
	if day == s.day {
		return nil
	}
	if err := os.MkdirAll(s.dir, 0o777); err != nil {
		return err
	}
	name := "wing_" + day + ".log"
	file, err := os.OpenFile(filepath.Join(s.dir, name), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o666)
	if err != nil {
		return err
	}
	if s.file != nil {
		_ = s.file.Close()
	}
	s.day, s.file = day, file
	updateLink(s.dir, name)
	s.prune(now)
	return nil
}

func updateLink(dir, target string) {
	temp, err := os.MkdirTemp(dir, ".new-log-")
	if err != nil {
		return
	}
	defer os.RemoveAll(temp)
	link := filepath.Join(temp, "new.log")
	if os.Symlink(target, link) == nil {
		_ = os.Rename(link, filepath.Join(dir, "new.log"))
	}
}

func (s *Sink) prune(now time.Time) {
	cutoff := now.Local().AddDate(0, 0, 1-RetentionDays).Format(time.DateOnly)
	entries, _ := os.ReadDir(s.dir)
	for _, entry := range entries {
		day, prefix := strings.CutPrefix(entry.Name(), "wing_")
		day, suffix := strings.CutSuffix(day, ".log")
		if !prefix || !suffix || day >= cutoff || entry.IsDir() {
			continue
		}
		if _, err := time.Parse(time.DateOnly, day); err == nil {
			_ = os.Remove(filepath.Join(s.dir, entry.Name()))
		}
	}
}
