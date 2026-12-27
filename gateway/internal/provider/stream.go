package provider

import (
	"encoding/json"
	"fmt"
	"maps"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

// Accumulator provides a concurrent snapshot of one active Generate call.
// Its zero value is ready to use. Each call needs its own accumulator.
type Accumulator struct {
	mu    sync.Mutex
	state *attemptState
}

type attemptState struct {
	attempt       int
	protocol      Protocol
	model         string
	requestID     string
	segments      []CacheSegment
	started       time.Time
	headerTime    time.Duration
	firstToken    time.Time
	usage         *conversation.Usage
	stopReason    *string
	final         []conversation.Block
	text          strings.Builder
	thinking      strings.Builder
	tools         []conversation.Block
	indexed       map[int]*anthropicBlock
	pending       map[int]*pendingCall
	toolOrder     []int
	toolAttempted bool
	anthroUsage   anthropicUsage
}

type pendingCall struct {
	id          string
	name        string
	args        strings.Builder
	emitted     int
	invalidUTF8 bool
}

func (c *pendingCall) delta(final bool) ToolDelta {
	fragment := c.args.String()[c.emitted:]
	c.emitted = c.args.Len()
	return ToolDelta{ID: c.id, Name: c.name, ArgsFragment: fragment, Final: final}
}

func (a *Accumulator) begin(attempt int, protocol Protocol, model string) {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.state = &attemptState{attempt: attempt, protocol: protocol, model: model, pending: make(map[int]*pendingCall)}
	if protocol == Anthropic {
		a.state.indexed = make(map[int]*anthropicBlock)
	}
}

func (a *Accumulator) received(started time.Time, headerTime time.Duration, requestID string, segments []CacheSegment) {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.state.started = started
	a.state.headerTime = headerTime
	a.state.requestID = requestID
	a.state.segments = segments
}

// Snapshot returns independent copies of the blocks, pending tools and usage.
func (a *Accumulator) Snapshot() Result {
	a.mu.Lock()
	defer a.mu.Unlock()
	s := a.state
	if s == nil || s.attempt == 0 {
		return Result{}
	}
	blocks, pending := s.snapshotFrame()
	return Result{
		Attempt: s.attempt, Blocks: blocks, Pending: pending, Final: s.final != nil,
		Unfinished: len(s.pending), ToolAttempted: s.toolAttempted, Usage: cloneUsage(s.usage), StopReason: copyPointer(s.stopReason),
		CacheSegments: cloneSegments(s.segments),
	}
}

// SnapshotFrame returns independent copies of the blocks and pending tools from one cut of the active attempt.
func (a *Accumulator) SnapshotFrame() ([]conversation.Block, []PendingTool) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.state == nil || a.state.attempt == 0 {
		return nil, nil
	}
	return a.state.snapshotFrame()
}

func (s *attemptState) snapshotFrame() ([]conversation.Block, []PendingTool) {
	blocks := s.final
	if blocks == nil {
		if s.protocol == Anthropic {
			blocks = s.anthropicBlocks()
		} else {
			blocks = openAIBlocks(s.thinking.String(), s.text.String(), s.tools)
		}
	}
	var pending []PendingTool
	for _, index := range slices.Sorted(maps.Keys(s.pending)) {
		call := s.pending[index]
		if call.id != "" {
			pending = append(pending, PendingTool{ID: call.id, Name: call.name, ArgsFragment: call.args.String()})
		}
	}
	return cloneBlocks(blocks), pending
}

func (s *attemptState) tick() {
	if s.firstToken.IsZero() {
		s.firstToken = time.Now()
	}
}

func (s *attemptState) streamUsage(prompt, completion, cached json.Number) *conversation.Usage {
	elapsed := s.headerTime
	var decodeElapsed time.Duration
	if !s.firstToken.IsZero() {
		elapsed = s.firstToken.Sub(s.started)
		decodeElapsed = time.Since(s.firstToken)
	}
	return s.makeUsage(prompt, completion, cached, elapsed, decodeElapsed)
}

func (s *attemptState) makeUsage(prompt, completion, cached json.Number, elapsed, decodeElapsed time.Duration) *conversation.Usage {
	usage := &conversation.Usage{
		Model: s.model, RequestID: s.requestID, StopReason: s.stopReason,
		FirstChunkRTMS: float64(elapsed) / float64(time.Millisecond),
	}
	usage.SetTokenCounts(prompt, completion, cached)
	usage.TokensPerSecond = decodeRate(usage.CompletionTokens, decodeElapsed)
	return usage
}

func decodeRate(count int64, elapsed time.Duration) float64 {
	if count > 0 && elapsed > 0 {
		return float64(count) / elapsed.Seconds()
	}
	return 0
}

func (s *attemptState) publish(frame Frame) Frame {
	frame.Attempt = s.attempt
	s.toolAttempted = s.toolAttempted || frame.ToolAttempted
	if frame.Usage != nil {
		if frame.Usage.HasTokenCounts() || s.usage == nil || !s.usage.HasTokenCounts() {
			s.usage = frame.Usage
		}
		if frame.Usage.HasTokenCounts() {
			frame.CacheSegments = cloneSegments(s.segments)
		}
		frame.Usage = cloneUsage(frame.Usage)
	}
	frame.Blocks = cloneBlocks(frame.Blocks)
	frame.ToolCalls = cloneBlocks(frame.ToolCalls)
	return frame
}

func cloneUsage(usage *conversation.Usage) *conversation.Usage {
	out := copyPointer(usage)
	if out != nil {
		out.StopReason = copyPointer(usage.StopReason)
	}
	return out
}

func cloneBlocks(blocks []conversation.Block) []conversation.Block {
	cloned := slices.Clone(blocks)
	for i := range cloned {
		block := &cloned[i]
		block.Signature = copyPointer(block.Signature)
		block.InputError = copyPointer(block.InputError)
		block.Input = slices.Clone(block.Input)
	}
	return cloned
}

func cloneSegments(segments []CacheSegment) []CacheSegment {
	cloned := slices.Clone(segments)
	for i := range cloned {
		source := copyPointer(cloned[i].Src)
		if source != nil {
			source.MTime = copyPointer(source.MTime)
			source.Size = copyPointer(source.Size)
		}
		cloned[i].Src = source
	}
	return cloned
}

func (a *Accumulator) stream(data string) (*Frame, error) {
	var event struct {
		Type  string
		Error json.RawMessage
	}
	if !strings.HasPrefix(strings.TrimSpace(data), "{") || json.Unmarshal([]byte(data), &event) != nil {
		return nil, nil
	}
	if event.Type == "error" || len(event.Error) > 0 && string(event.Error) != "null" {
		var detail struct{ Message string }
		_ = json.Unmarshal(event.Error, &detail)
		if detail.Message == "" {
			detail.Message = data
		}
		return nil, &StreamError{Data: json.RawMessage(data), Message: detail.Message}
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	s := a.state
	var frame *Frame
	if s.protocol == Anthropic {
		frame = s.anthropicEvent(event.Type, []byte(data))
	} else {
		var err error
		frame, err = s.openAIEvent([]byte(data))
		if err != nil {
			return nil, err
		}
	}
	if frame == nil {
		return nil, nil
	}
	published := s.publish(*frame)
	return &published, nil
}

func (a *Accumulator) finishOpenAI() Frame {
	a.mu.Lock()
	defer a.mu.Unlock()
	s := a.state
	s.final = openAIBlocks(s.thinking.String(), s.text.String(), s.tools)
	return s.publish(Frame{Blocks: s.final, Usage: s.streamUsage("", "", "")})
}

func (a *Accumulator) nonStreaming(body []byte, elapsed time.Duration) (Frame, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if !strings.HasPrefix(strings.TrimSpace(string(body)), "{") {
		return Frame{}, fmt.Errorf("provider response must be a JSON object")
	}
	if a.state.protocol == Anthropic {
		return a.state.anthropicResponse(body, elapsed)
	}
	return a.state.openAIResponse(body, elapsed)
}

func zeroInfo(block conversation.Block) bool {
	return block.Type == conversation.BlockText && block.Text == "" ||
		block.Type == conversation.BlockThinking && !block.Redacted && strings.TrimSpace(block.Thinking) == "" && value(block.Signature) == ""
}

func parseToolInput(raw string) (json.RawMessage, *string) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return json.RawMessage(`{}`), nil
	}
	if !json.Valid([]byte(raw)) {
		var discarded json.RawMessage
		err := json.Unmarshal([]byte(raw), &discarded)
		message := fmt.Sprintf("Invalid JSON in tool call arguments: %v. Arguments received:\n%s", err, raw)
		return json.RawMessage(`{}`), &message
	}
	if trimmed[0] == '{' {
		if !validToolUnicode([]byte(trimmed)) {
			message := toolUnicodeError
			return json.RawMessage(`{}`), &message
		}
		return json.RawMessage(trimmed), nil
	}
	var kind string
	switch trimmed[0] {
	case '[':
		kind = "list"
	case '"':
		kind = "str"
	case 'n':
		kind = "NoneType"
	case 't', 'f':
		kind = "bool"
	default:
		kind = "int"
		if strings.ContainsAny(trimmed, ".eE") {
			kind = "float"
		}
	}
	message := fmt.Sprintf("Tool call arguments must be a JSON object, got %s. Arguments received:\n%s", kind, raw)
	return json.RawMessage(`{}`), &message
}

func finalizedTool(id, name, raw string) conversation.Block {
	input, inputError := parseToolInput(raw)
	return conversation.Block{Type: conversation.BlockToolUse, ID: id, Name: name, Input: input, InputError: inputError}
}
