package storage

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"os"
	"strconv"
	"syscall"

	"github.com/lpdink/wing-agent/gateway/internal/scalar"
)

// Metadata is the session's optional metadata.json snapshot. Pointer fields
// distinguish unset values from explicit overrides, including an empty tool set.
type Metadata struct {
	ToolSnapshot       string             `json:"-"`
	SessionName        *string            `json:"session_name,omitempty"`
	Workspace          *string            `json:"workspace,omitempty"`
	LastInteraction    *string            `json:"last_interaction,omitempty"`
	ForkedFrom         *string            `json:"forked_from,omitempty"`
	ParentSessionID    *string            `json:"parent_session_id,omitempty"`
	TemplateName       *string            `json:"template_name,omitempty"`
	ModelID            *string            `json:"model_id,omitempty"`
	ModelName          *string            `json:"model_name,omitempty"`
	ProviderName       *string            `json:"provider_name,omitempty"`
	SystemPrompt       *string            `json:"system_prompt,omitempty"`
	AppendSystemPrompt *string            `json:"append_system_prompt,omitempty"`
	Tools              *[]string          `json:"tools,omitempty"`
	Thinking           *bool              `json:"thinking,omitempty"`
	ReasoningEffort    *string            `json:"reasoning_effort,omitempty"`
	Yolo               *bool              `json:"yolo,omitempty"`
	MaxTurns           *int               `json:"max_turns,omitempty"`
	Tags               []string           `json:"tags,omitempty"`
	TagMeta            map[string]TagMeta `json:"tag_meta,omitempty"`
	Creation           *SessionCreation   `json:"creation,omitempty"`
	Usage              *SessionUsage      `json:"usage,omitempty"`
	LastTurnEnd        *string            `json:"last_turn_end,omitempty"`
	LastTurnSubtype    *string            `json:"last_turn_subtype,omitempty"`
	maxTurnsExact      string
}

// InheritMaxTurns copies the recorded limit, including any digits outside
// the execution range, or uses the resolved default for an unbound parent.
func (m *Metadata) InheritMaxTurns(parent Metadata, resolved *int) {
	m.MaxTurns, m.maxTurnsExact = resolved, ""
	if parent.MaxTurns != nil {
		m.maxTurnsExact = parent.maxTurnsExact
	}
}

// SessionCreation records the initial binding and creation time across restarts.
type SessionCreation struct {
	CreatedAt    string  `json:"created_at"`
	Workspace    *string `json:"workspace,omitempty"`
	TemplateName *string `json:"template_name,omitempty"`
	ModelID      *string `json:"model_id,omitempty"`
}

type TagMeta struct {
	AddedAt *string `json:"added_at,omitempty"`
}

// SessionUsage is the disk representation of accumulated counters.
type SessionUsage struct {
	UserMessages     int64 `json:"user_messages"`
	HumanMessages    int64 `json:"human_messages"`
	LLMCalls         int64 `json:"llm_calls"`
	ToolCalls        int64 `json:"tool_calls"`
	Turns            int64 `json:"turns"`
	PromptTokens     int64 `json:"prompt_tokens"`
	CompletionTokens int64 `json:"completion_tokens"`
	CachedTokens     int64 `json:"cached_tokens"`
	LLMTimeMS        int64 `json:"llm_time_ms"`
	ToolTimeMS       int64 `json:"tool_time_ms"`
	exact            map[string]string
}

func encodeMetadata(meta Metadata) ([]byte, error) {
	if meta.Tools != nil && *meta.Tools == nil {
		empty := []string{}
		meta.Tools = &empty
	}
	// A runtime int may be saturated on load. Preserve the original disk
	// integer when saving unrelated changes to that metadata.
	type fields Metadata
	var maxTurns *json.Number
	if meta.MaxTurns != nil {
		value := storedInteger(int64(*meta.MaxTurns), meta.maxTurnsExact)
		maxTurns = &value
	}
	return json.Marshal(struct {
		fields
		ToolSnapshot string       `json:"tool_snapshot,omitempty"`
		MaxTurns     *json.Number `json:"max_turns,omitempty"`
	}{fields: fields(meta), ToolSnapshot: meta.ToolSnapshot, MaxTurns: maxTurns})
}

func decodeMetadata(data []byte) (Metadata, error) {
	// A non-finite value must never turn into an unset override.
	data = readObject(data, "[null]")
	if data == nil || !validUnicodeEscapes(data) {
		return Metadata{}, ErrInvalidRecord
	}
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(data, &raw); err != nil {
		return Metadata{}, err
	}
	var meta Metadata
	stringFields := map[string]**string{
		"session_name": &meta.SessionName, "workspace": &meta.Workspace,
		"last_interaction": &meta.LastInteraction, "forked_from": &meta.ForkedFrom,
		"parent_session_id": &meta.ParentSessionID, "template_name": &meta.TemplateName,
		"model_id": &meta.ModelID, "model_name": &meta.ModelName, "provider_name": &meta.ProviderName,
		"system_prompt": &meta.SystemPrompt, "append_system_prompt": &meta.AppendSystemPrompt,
		"reasoning_effort": &meta.ReasoningEffort, "last_turn_end": &meta.LastTurnEnd,
		"last_turn_subtype": &meta.LastTurnSubtype,
	}
	for key, dest := range stringFields {
		if value, ok := raw[key]; ok {
			if err := json.Unmarshal(value, dest); err != nil {
				return Metadata{}, fmt.Errorf("%s: %w", key, err)
			}
		}
	}
	for key, dest := range map[string]**bool{"thinking": &meta.Thinking, "yolo": &meta.Yolo} {
		if value, ok := raw[key]; ok {
			if err := json.Unmarshal(value, dest); err != nil || *dest == nil {
				return Metadata{}, fmt.Errorf("%s: invalid boolean", key)
			}
		}
	}
	if value, ok := raw["max_turns"]; ok {
		integer, exact, err := diskInteger(value)
		if err != nil {
			return Metadata{}, fmt.Errorf("max_turns: %w", err)
		}
		turns := int(integer)
		meta.MaxTurns, meta.maxTurnsExact = &turns, exact
	}
	var err error
	if value := raw["creation"]; present(value) {
		if err := json.Unmarshal(value, &meta.Creation); err != nil {
			return Metadata{}, fmt.Errorf("creation: %w", err)
		}
	}
	if value, ok := raw["tools"]; ok {
		tools, err := diskStrings(value)
		if err != nil {
			return Metadata{}, fmt.Errorf("tools: %w", err)
		}
		meta.Tools = &tools
	}
	if value, ok := raw["tool_snapshot"]; ok {
		if err := json.Unmarshal(value, &meta.ToolSnapshot); err != nil || meta.Tools == nil || !validToolSnapshot(meta.ToolSnapshot) {
			return Metadata{}, fmt.Errorf("tool_snapshot: %w", ErrInvalidRecord)
		}
	}
	if value := raw["tags"]; present(value) {
		meta.Tags, err = diskStrings(value)
		if err != nil {
			return Metadata{}, fmt.Errorf("tags: %w", err)
		}
	}
	if value, ok := raw["usage"]; ok {
		if err := json.Unmarshal(value, &meta.Usage); err != nil {
			return Metadata{}, fmt.Errorf("usage: %w", err)
		}
		if meta.Usage == nil {
			return Metadata{}, errors.New("usage: expected an object")
		}
	}
	// Parse each tag independently so one damaged nested record stays local.
	var tagRecords map[string]json.RawMessage
	if json.Unmarshal(raw["tag_meta"], &tagRecords) == nil {
		for key, record := range tagRecords {
			var fields map[string]json.RawMessage
			if json.Unmarshal(record, &fields) != nil || fields == nil {
				continue
			}
			var tag TagMeta
			if value := fields["added_at"]; value != nil && json.Unmarshal(value, &tag.AddedAt) != nil {
				continue
			}
			if meta.TagMeta == nil {
				meta.TagMeta = make(map[string]TagMeta)
			}
			meta.TagMeta[key] = tag
		}
	}
	return meta, nil
}

func present(raw json.RawMessage) bool {
	return len(raw) != 0 && string(raw) != "null"
}

func diskStrings(raw json.RawMessage) ([]string, error) {
	var values []*string
	if err := json.Unmarshal(raw, &values); err != nil {
		return nil, err
	}
	if values == nil {
		return nil, errors.New("expected an array of strings")
	}
	result := make([]string, len(values))
	for i, value := range values {
		if value == nil {
			return nil, fmt.Errorf("null string at index %d", i)
		}
		result[i] = *value
	}
	return result, nil
}

func diskInteger(value json.RawMessage) (int64, string, error) {
	// SaveMetadata writes decimal integers, except when preserving an exact
	// count would require expanding more than 4096 trailing zeros.
	token := string(value)
	digits, err := scalar.Integer(token, 4096)
	if err == strconv.ErrRange {
		if value[0] == '-' {
			return math.MinInt64, token, nil
		}
		return math.MaxInt64, token, nil
	}
	if err != nil || digits != token {
		return 0, "", errors.New("expected a JSON integer")
	}
	n, err := strconv.ParseInt(digits, 10, 64)
	if errors.Is(err, strconv.ErrRange) {
		return n, digits, nil
	}
	return n, "", err
}

func storedInteger(value int64, exact string) json.Number {
	if exact != "" && ((value == math.MaxInt64 && exact[0] != '-') || (value == math.MinInt64 && exact[0] == '-')) {
		return json.Number(exact)
	}
	return json.Number(strconv.FormatInt(value, 10))
}

func (usage *SessionUsage) UnmarshalJSON(data []byte) error {
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	*usage = SessionUsage{}
	fields := usage.fields()
	for key, dest := range fields {
		if value, ok := raw[key]; ok {
			integer, exact, err := diskInteger(value)
			if err != nil {
				return fmt.Errorf("%s: %w", key, err)
			}
			*dest = integer
			if exact != "" {
				if usage.exact == nil {
					usage.exact = make(map[string]string)
				}
				usage.exact[key] = exact
			}
		}
	}
	return nil
}

func (usage SessionUsage) MarshalJSON() ([]byte, error) {
	fields := usage.fields()
	values := make(map[string]json.Number, len(fields))
	for key, value := range fields {
		values[key] = storedInteger(*value, usage.exact[key])
	}
	return json.Marshal(values)
}

func (usage *SessionUsage) fields() map[string]*int64 {
	return map[string]*int64{
		"user_messages": &usage.UserMessages, "human_messages": &usage.HumanMessages, "llm_calls": &usage.LLMCalls,
		"tool_calls": &usage.ToolCalls, "turns": &usage.Turns,
		"prompt_tokens": &usage.PromptTokens, "completion_tokens": &usage.CompletionTokens,
		"cached_tokens": &usage.CachedTokens, "llm_time_ms": &usage.LLMTimeMS, "tool_time_ms": &usage.ToolTimeMS,
	}
}

// ErrMetadataUnavailable distinguishes unreadable snapshots from absent overrides.
var ErrMetadataUnavailable = errors.New("session metadata unavailable")

func loadMetadata(dir string) (*Metadata, error) {
	if exists, err := realDirectory(dir); err != nil || !exists {
		return nil, err
	}
	path := pathIn(dir, metadataFile)
	data, err := readMetadataFile(context.Background(), path, os.OpenFile)
	if err != nil {
		return nil, fmt.Errorf("%w at %q: %w", ErrMetadataUnavailable, path, err)
	}
	if data == nil {
		return nil, nil
	}
	meta, err := decodeMetadata(data)
	if err != nil {
		return nil, fmt.Errorf("%w at %q: %w", ErrMetadataUnavailable, path, err)
	}
	return &meta, nil
}

// Only a missing directory entry permits a session to inherit its defaults.
func readMetadataFile(ctx context.Context, path string, open func(string, int, fs.FileMode) (*os.File, error)) ([]byte, error) {
	file, err := openMetadataFile(path, open)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer file.Close()
	return io.ReadAll(summaryReader{ctx, file})
}

func openMetadataFile(path string, open func(string, int, fs.FileMode) (*os.File, error)) (*os.File, error) {
	file, err := open(path, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return nil, err
	}
	info, err := file.Stat()
	if err == nil && !info.Mode().IsRegular() {
		err = fs.ErrInvalid
	}
	if err != nil {
		file.Close()
		return nil, err
	}
	return file, nil
}

func (s *FileStore) LoadMetadata(id string) (*Metadata, error) {
	var confirmed historyBatch
	defer func() { s.recordAppend(confirmed) }()
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	id, unlock, err := s.lockSession(id, false, false)
	if err != nil {
		return nil, err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	directory, err := realDirectory(dir)
	if err != nil || !directory {
		return nil, err
	}
	intent, err := liveBindingState(dir)
	if err != nil {
		return nil, errors.Join(ErrRecoveryRequired, err)
	}
	if err := s.confirmBindingRead(id, dir, intent, &confirmed); err != nil {
		return nil, err
	}
	return loadMetadata(dir)
}

func (s *FileStore) SaveMetadata(id string, meta Metadata) error {
	var confirmed historyBatch
	defer func() { s.recordAppend(confirmed) }()
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	data, err := encodeMetadata(meta)
	if err != nil {
		return err
	}
	id, unlock, err := s.lockSession(id, true, string(data) != "{}")
	if err != nil {
		return err
	}
	defer unlock()
	dir := pathIn(s.root, id)
	path := pathIn(dir, metadataFile)
	if err := s.settleBinding(id, dir, &confirmed); err != nil {
		return err
	}
	// A loaded owner can outlive damage to its on-disk snapshot. Never replace
	// an unreadable original with a title edit, tags or a usage flush.
	current, err := loadMetadata(dir)
	if err != nil || current == nil && string(data) == "{}" {
		return err
	}
	return atomicWrite(path, data)
}
