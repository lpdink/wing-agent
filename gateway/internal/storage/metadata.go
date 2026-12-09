package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"io/fs"
	"log/slog"
	"os"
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
	Usage              *SessionUsage      `json:"usage,omitempty"`
	LastTurnEnd        *string            `json:"last_turn_end,omitempty"`
	LastTurnSubtype    *string            `json:"last_turn_subtype,omitempty"`
}

type TagMeta struct {
	AddedAt *string `json:"added_at,omitempty"`
}

// SessionUsage is the disk representation of accumulated counters.
type SessionUsage struct {
	UserMessages     int64 `json:"user_messages"`
	LLMCalls         int64 `json:"llm_calls"`
	ToolCalls        int64 `json:"tool_calls"`
	Turns            int64 `json:"turns"`
	PromptTokens     int64 `json:"prompt_tokens"`
	CompletionTokens int64 `json:"completion_tokens"`
	CachedTokens     int64 `json:"cached_tokens"`
	LLMTimeMS        int64 `json:"llm_time_ms"`
	ToolTimeMS       int64 `json:"tool_time_ms"`
}

func encodeMetadata(meta Metadata) ([]byte, error) {
	if meta.Tools != nil && *meta.Tools == nil {
		empty := []string{}
		meta.Tools = &empty
	}
	return json.Marshal(meta)
}

func decodeMetadata(data []byte) (Metadata, error) {
	if !isJSONObject(bytes.Trim(data, " \t\r\n")) {
		return Metadata{}, ErrInvalidRecord
	}
	// Raw entries let individual corrupt tag records be dropped without losing
	// the rest of the session snapshot.
	type fields Metadata
	var decoded struct {
		fields
		TagMeta json.RawMessage `json:"tag_meta"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return Metadata{}, err
	}
	var tags map[string]json.RawMessage
	if json.Unmarshal(decoded.TagMeta, &tags) == nil {
		for tag, raw := range tags {
			var meta TagMeta
			if !isJSONObject(raw) || json.Unmarshal(raw, &meta) != nil {
				continue
			}
			if decoded.fields.TagMeta == nil {
				decoded.fields.TagMeta = make(map[string]TagMeta)
			}
			decoded.fields.TagMeta[tag] = meta
		}
	}
	return Metadata(decoded.fields), nil
}

func loadMetadata(dir string) *Metadata {
	path := pathIn(dir, metadataFile)
	data, err := os.ReadFile(path)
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
	if err := ValidateSessionID(id); err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return loadMetadata(pathIn(s.root, id)), nil
}

func (s *FileStore) SaveMetadata(id string, meta Metadata) error {
	if err := ValidateSessionID(id); err != nil {
		return err
	}
	data, err := encodeMetadata(meta)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	id, err = s.liveWriteID(id, nil)
	if err != nil {
		return err
	}
	path := pathIn(pathIn(s.root, id), metadataFile)
	if string(data) == "{}" {
		info, err := stat(path)
		if err != nil || info == nil {
			return err
		}
	}
	return atomicWrite(path, data)
}
