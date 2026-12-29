// Package conversation models the ordered message chain and its projection to model context.
package conversation

import "encoding/json"

// Role identifies how a message participates in a conversation.
type Role string

const (
	RoleSystem    Role = "system"
	RoleUser      Role = "user"
	RoleAssistant Role = "assistant"
	RoleTool      Role = "tool"
)

// BlockType identifies the ordered blocks of an assistant message.
type BlockType string

const (
	BlockText     BlockType = "text"
	BlockThinking BlockType = "thinking"
	BlockToolUse  BlockType = "tool_use"
)

// Block is a text, thinking, or tool-use block. Input retains JSON key order
// and number precision for both provider projection and historical replay.
type Block struct {
	Type       BlockType
	Text       string
	Thinking   string
	Signature  *string
	Redacted   bool
	ID         string
	Name       string
	Input      json.RawMessage
	InputError *string
}

// MediaRef names content-addressed image data in the session's media store.
type MediaRef struct {
	ID     string  `json:"id"`
	MIME   string  `json:"mime"`
	Bytes  int64   `json:"bytes"`
	Width  int64   `json:"width"`
	Height int64   `json:"height"`
	Name   *string `json:"name,omitempty"`
}

// Usage records consumption as reported by a provider.
type Usage struct {
	PromptTokens            int64 `json:"prompt_tokens"`
	CompletionTokens        int64 `json:"completion_tokens"`
	CachedTokens            int64 `json:"cached_tokens"`
	promptTokenOverflow     json.Number
	completionTokenOverflow json.Number
	cachedTokenOverflow     json.Number
	FirstChunkRTMS          float64 `json:"first_chunk_rt_ms"`
	TokensPerSecond         float64 `json:"tokens_per_sec"`
	Model                   string  `json:"model"`
	RequestID               string  `json:"request_id"`
	StopReason              *string `json:"stop_reason,omitempty"`
}

// Message stores conversation facts. Assistant text, thinking, and tool calls
// are derived from Blocks. The other roles can carry Content and Media.
type Message struct {
	UUID              string
	ParentUUID        string
	UnzipLastUUID     string
	UsageBoundaryUUID string
	Role              Role
	Timestamp         string
	Content           *string
	Blocks            []Block
	Media             []MediaRef
	OriginSessionID   string
	Sender            MessageSender
	ModelName         *string
	Workspace         *string
	ToolCallID        string
	ToolSuccess       *bool
	Usage             *Usage
	StopReason        *string

	// FlatToolCalls is used for flat tool call facts on non-assistant records.
	FlatToolCalls []ToolCall

	emptyUUID, emptyParent, emptyUnzip, emptyBoundary, emptyOrigin, emptyToolCall bool
	summaryOmittedMedia                                                           bool
}

// FailedToolWithMedia includes text-only summary copies of image-bearing failures.
func (m Message) FailedToolWithMedia() bool {
	return m.Role == RoleTool && m.ToolSuccess != nil && !*m.ToolSuccess && (len(m.Media) > 0 || m.summaryOmittedMedia)
}

type MessageSender string

const (
	SenderUser       MessageSender = "user"
	SenderAgent      MessageSender = "agent"
	SenderWake       MessageSender = "wake"
	SenderSystem     MessageSender = "system"
	SenderCompaction MessageSender = "compaction"
	SenderMixed      MessageSender = "mixed"
)

func (s MessageSender) Valid() bool {
	switch s {
	case SenderUser, SenderAgent, SenderWake, SenderSystem, SenderCompaction, SenderMixed:
		return true
	}
	return false
}

// UserText also accepts historical messages whose sender was absent.
func (s MessageSender) UserText() bool {
	return s == "" || s == SenderUser || s == SenderAgent
}

// ToolCall is the flat history projection of a tool use.
type ToolCall struct {
	ID             string          `json:"id"`
	Name           string          `json:"name"`
	Arguments      json.RawMessage `json:"arguments"`
	ArgumentsError *string         `json:"arguments_error,omitempty"`
}
