package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"math"
	"math/big"
	"os"
	"regexp"
	"strconv"
	"strings"
)

// Metadata is the session's optional metadata.json snapshot. Pointer fields
// distinguish unset values from explicit overrides, including an empty tool set.
type Metadata struct {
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
		MaxTurns *json.Number `json:"max_turns,omitempty"`
	}{fields: fields(meta), MaxTurns: maxTurns})
}

func decodeMetadata(data []byte) (Metadata, error) {
	if !isJSONObject(bytes.Trim(data, " \t\r\n")) || !validUnicodeEscapes(data) {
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
		if value := raw[key]; present(value) {
			flag, ok := diskBool(value)
			if !ok {
				return Metadata{}, fmt.Errorf("%s: invalid boolean", key)
			}
			*dest = &flag
		}
	}
	if value := raw["max_turns"]; present(value) {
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
	if value := raw["tools"]; present(value) {
		tools, err := diskStrings(value)
		if err != nil {
			return Metadata{}, fmt.Errorf("tools: %w", err)
		}
		meta.Tools = &tools
	}
	if value := raw["tags"]; present(value) {
		meta.Tags, err = diskStrings(value)
		if err != nil {
			return Metadata{}, fmt.Errorf("tags: %w", err)
		}
	}
	if value := raw["usage"]; present(value) {
		meta.Usage = &SessionUsage{}
		if err := json.Unmarshal(value, meta.Usage); err != nil {
			return Metadata{}, fmt.Errorf("usage: %w", err)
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

func diskBool(value json.RawMessage) (bool, bool) {
	var text string
	if json.Unmarshal(value, &text) == nil {
		switch strings.ToLower(text) {
		case "true", "1", "on", "t", "y", "yes":
			return true, true
		case "false", "0", "off", "f", "n", "no":
			return false, true
		default:
			return false, false
		}
	}
	if bytes.Equal(value, []byte("true")) || bytes.Equal(value, []byte("false")) {
		return value[0] == 't', true
	}
	number, err := strconv.ParseFloat(string(value), 64)
	return number == 1, err == nil && (number == 0 || number == 1)
}

var integerString = regexp.MustCompile(`^[+-]?[0-9](_?[0-9])*(\.0+)?$`)

func diskInteger(value json.RawMessage) (int64, string, error) {
	if !present(value) {
		return 0, "", errors.New("missing integer")
	}
	text := string(value)
	switch value[0] {
	case 't':
		text = "1"
	case 'f':
		text = "0"
	case '"':
		if err := json.Unmarshal(value, &text); err != nil {
			return 0, "", err
		}
		text = strings.TrimSpace(text)
		if !integerString.MatchString(text) {
			return 0, "", fmt.Errorf("invalid integer %q", text)
		}
		text, _, _ = strings.Cut(strings.ReplaceAll(text, "_", ""), ".")
	}
	if integer, ok := new(big.Int).SetString(text, 10); ok {
		if integer.IsInt64() {
			return integer.Int64(), "", nil
		}
		if integer.Sign() > 0 {
			return math.MaxInt64, integer.String(), nil
		}
		return math.MinInt64, integer.String(), nil
	}
	floating, err := strconv.ParseFloat(text, 64)
	if err != nil || math.IsInf(floating, 0) || math.IsNaN(floating) || floating != math.Trunc(floating) ||
		floating < math.MinInt64 || floating >= -float64(math.MinInt64) {
		return 0, "", fmt.Errorf("invalid integer %q", text)
	}
	return int64(floating), "", nil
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

func loadMetadata(dir string) *Metadata {
	directory, err := realDirectory(dir)
	if err != nil {
		slog.Warn("Could not inspect session metadata directory", "path", dir, "error", err)
		return &Metadata{}
	}
	if !directory {
		return nil
	}
	path := pathIn(dir, metadataFile)
	data, err := os.ReadFile(path)
	return metadataFromRead(path, data, err)
}

func metadataFromRead(path string, data []byte, err error) *Metadata {
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err == nil {
		var meta Metadata
		meta, err = decodeMetadata(data)
		if err == nil {
			return &meta
		}
	}
	slog.Warn("Corrupted session metadata, treating as empty", "path", path, "error", err)
	return &Metadata{}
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
		return loadMetadata(dir), nil
	}
	intent, err := liveBindingState(dir)
	if err != nil {
		return nil, errors.Join(ErrRecoveryRequired, err)
	}
	if err := s.confirmBindingRead(id, dir, intent, &confirmed); err != nil {
		return nil, err
	}
	return loadMetadata(dir), nil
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
	if string(data) == "{}" {
		directory, err := realDirectory(dir)
		if err != nil || !directory {
			return err
		}
		info, err := stat(path)
		if err != nil || info == nil {
			return err
		}
	}
	return atomicWrite(path, data)
}
