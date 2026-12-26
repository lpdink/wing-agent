package provider

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"time"
)

const (
	fallbackTimeout      = 1200 * time.Second
	terminalDrainTimeout = 500 * time.Millisecond
	terminalDrainBytes   = 64 << 10
)

// HTTPError retains the full upstream response while limiting its display.
type HTTPError struct {
	StatusCode int
	URL        string
	Body       string
}

func (e *HTTPError) Error() string {
	snippet := e.Body
	if snippet == "" {
		snippet = "<empty body>"
	}
	count := 0
	for index := range snippet {
		if count == 1000 {
			snippet = snippet[:index]
			break
		}
		count++
	}
	return fmt.Sprintf("LLM API error %d for url %s: %s", e.StatusCode, e.URL, snippet)
}

func retryable(err error) bool {
	var upstream *HTTPError
	if !errors.As(err, &upstream) || upstream.StatusCode < 400 || upstream.StatusCode >= 500 {
		return true
	}
	switch upstream.StatusCode {
	case http.StatusRequestTimeout, http.StatusTooEarly, http.StatusTooManyRequests:
		return true
	default:
		return false
	}
}

// StreamError is an error sent as an SSE event by the upstream.
type StreamError struct {
	Data    json.RawMessage
	Message string
}

func (e *StreamError) Error() string { return "LLM stream error: " + e.Message }

// TimeoutError identifies the phase that exhausted its time budget.
type TimeoutError struct {
	Class    string
	Duration time.Duration
}

func (e *TimeoutError) Error() string {
	switch e.Class {
	case "header_timeout":
		return fmt.Sprintf("LLM response header timeout after %s (no response to the streaming request)", e.Duration)
	case "stream_idle":
		return fmt.Sprintf("LLM stream stalled: no complete SSE line for %s after response header", e.Duration)
	default:
		return fmt.Sprintf("LLM request timeout after %s", e.Duration)
	}
}

func (e *TimeoutError) Timeout() bool { return true }

func (e *TimeoutError) Unwrap() error { return context.DeadlineExceeded }

// ErrorClass maps provider failures to the LLM telemetry vocabulary.
func ErrorClass(err error) string {
	var timeout *TimeoutError
	var upstream *HTTPError
	var stream *StreamError
	var network net.Error
	switch {
	case errors.Is(err, ErrClosed):
		return "closed"
	case errors.As(err, &timeout):
		return timeout.Class
	case errors.As(err, &stream):
		return "stream_error"
	case errors.As(err, &upstream):
		switch {
		case upstream.StatusCode == 429:
			return "http_429"
		case upstream.StatusCode >= 500:
			return "http_5xx"
		default:
			return "http_4xx"
		}
	case errors.As(err, &network) && network.Timeout():
		return "timeout"
	case errors.As(err, &network), errors.Is(err, io.ErrUnexpectedEOF):
		return "connect"
	default:
		return "other"
	}
}

func stopTimeout(cancel context.CancelCauseFunc, timeout time.Duration, class string) func() {
	if timeout <= 0 {
		cancel(&TimeoutError{Class: class, Duration: timeout})
		return func() {}
	}
	finished := make(chan struct{})
	timer := time.AfterFunc(timeout, func() {
		cancel(&TimeoutError{Class: class, Duration: timeout})
		close(finished)
	})
	var once sync.Once
	return func() {
		once.Do(func() {
			if !timer.Stop() {
				<-finished
			}
		})
	}
}

func (m *Min) exchange(ctx context.Context, call Call, request PreparedRequest, acc *Accumulator, emit func(Frame)) error {
	stream := call.Stream
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, request.URL, bytes.NewReader(request.Body))
	if err != nil {
		return err
	}
	req.Header = request.Headers
	started := time.Now()
	timeout, class := m.config.TimeoutTotal, "total_timeout"
	if stream {
		timeout, class = m.config.TimeoutFirstChunk, "header_timeout"
	}
	stop := stopTimeout(cancel, timeout, class)
	if !stream {
		defer stop()
	}
	resp, err := m.client.Do(req)
	if stream {
		stop()
	}
	if resp != nil {
		defer resp.Body.Close()
	}
	if cause := context.Cause(ctx); cause != nil {
		return cause
	}
	if err != nil {
		return err
	}
	requestID := resp.Header.Get("x-request-id")
	if m.config.Protocol == Anthropic {
		requestID = resp.Header.Get("request-id")
	}
	acc.received(started, time.Since(started), requestID, request.CacheSegments)
	if call.OnResponse != nil && resp.StatusCode >= 200 && resp.StatusCode < 300 {
		call.OnResponse(req.Context())
	}
	if resp.StatusCode >= 400 && resp.StatusCode < 600 {
		if stream {
			defer stopTimeout(cancel, fallbackTimeout, "timeout")()
		}
		body, err := io.ReadAll(resp.Body)
		if cause := context.Cause(ctx); cause != nil {
			return cause
		}
		if err != nil {
			return err
		}
		return &HTTPError{StatusCode: resp.StatusCode, URL: request.URL, Body: strings.ToValidUTF8(string(body), "\ufffd")}
	}
	if m.config.OnResponse != nil && resp.StatusCode >= 200 && resp.StatusCode < 300 {
		m.config.OnResponse(req.Context(), m.config.Protocol, stream)
	}
	if !stream {
		body, err := io.ReadAll(resp.Body)
		stop()
		if cause := context.Cause(ctx); cause != nil {
			return cause
		}
		if err != nil {
			return err
		}
		frame, err := acc.nonStreaming(body, time.Since(started))
		if err == nil {
			if frame.emptyPayload {
				m.logEmptyPayload(ctx, requestID, body)
			}
			emit(frame)
		}
		return err
	}
	reader := sseReader{reader: bufio.NewReader(resp.Body)}
	for {
		data, err := reader.next(ctx, cancel, m.config.StreamIdleTimeout)
		if cause := context.Cause(ctx); cause != nil {
			return cause
		}
		if errors.Is(err, io.EOF) || err == nil && data == "[DONE]" {
			if m.config.Protocol == OpenAI {
				emit(acc.finishOpenAI())
			}
			if err == nil {
				m.drainTerminalBody(cancel, reader.reader)
			}
			return nil
		}
		if err != nil {
			return err
		}
		frame, err := acc.stream(data)
		if err != nil {
			return err
		}
		if frame != nil {
			if frame.droppedTool != nil {
				m.config.Logger.WarnContext(ctx, "dropping tool_use block without an id", "name", *frame.droppedTool, "request_id", requestID)
			}
			emit(*frame)
			if frame.Blocks != nil {
				m.drainTerminalBody(cancel, reader.reader)
				return nil
			}
		}
	}
}

func (m *Min) logEmptyPayload(ctx context.Context, requestID string, body []byte) {
	var payload struct{ Error json.RawMessage }
	_ = json.Unmarshal(body, &payload)
	m.config.Logger.WarnContext(ctx, "provider response carries no completion", "provider", m.config.Name,
		"protocol", m.config.Protocol, "request_id", requestID, "error", fmt.Sprintf("%.200s", payload.Error))
}

// An authoritative response is already published. Drain ordinary HTTP tails
// to keep the connection reusable, and bound late data and network stalls.
func (m *Min) drainTerminalBody(cancel context.CancelCauseFunc, body io.Reader) {
	stop := stopTimeout(cancel, min(terminalDrainTimeout, m.config.StreamIdleTimeout), "stream_idle")
	defer stop()
	_, _ = io.CopyN(io.Discard, body, terminalDrainBytes+1)
}

// sseReader retains incomplete lines between reads and discards an incomplete
// event at EOF. A complete line, including a comment, renews the idle budget.
type sseReader struct {
	reader *bufio.Reader
	skipLF bool
}

func (r *sseReader) next(ctx context.Context, cancel context.CancelCauseFunc, idle time.Duration) (string, error) {
	var data []string
	for {
		if cause := context.Cause(ctx); cause != nil {
			return "", cause
		}
		stop := stopTimeout(cancel, idle, "stream_idle")
		line, err := r.line()
		stop()
		if err != nil {
			return "", err
		}
		if line == "" && len(data) > 0 {
			return strings.Join(data, "\n"), nil
		}
		field, value, _ := strings.Cut(line, ":")
		if field == "data" {
			data = append(data, strings.TrimPrefix(value, " "))
		}
	}
}

func (r *sseReader) line() (string, error) {
	var line strings.Builder
	for {
		b, err := r.reader.ReadByte()
		if err != nil {
			return "", err
		}
		if r.skipLF {
			r.skipLF = false
			if b == '\n' {
				continue
			}
		}
		switch b {
		case '\n', '\r':
			r.skipLF = b == '\r'
			return line.String(), nil
		default:
			line.WriteByte(b)
		}
	}
}
