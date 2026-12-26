// Package cache contains the pure facts shared by context preparation,
// provider projection, and the cache ledger.
package cache

import (
	"crypto/sha256"
	"encoding/hex"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/provider/internal/wirejson"
)

// Source is captured by conversation while loading a rule or skill.
type Source struct {
	Path  string  `json:"path"`
	MTime *string `json:"mtime,omitempty"`
	Size  *int64  `json:"size,omitempty"`
}

// Segment describes one ordered prefix segment for the cache ledger.
type Segment struct {
	Label string  `json:"label"`
	SHA   string  `json:"sha"`
	Chars int     `json:"chars"`
	Src   *Source `json:"src,omitempty"`
}

func Text(label, text string, source *Source) Segment {
	var quoted strings.Builder
	wirejson.AppendString(&quoted, text)
	return Segment{Label: label, SHA: shortSHA(quoted.String()), Chars: utf8.RuneCountInString(text), Src: source}
}

func Fingerprint(segments []Segment) string {
	var keys strings.Builder
	for i, segment := range segments {
		if i != 0 {
			keys.WriteByte('|')
		}
		keys.WriteString(segment.Label)
		keys.WriteByte(':')
		keys.WriteString(segment.SHA)
	}
	return shortSHA(keys.String())
}

// Object computes a protocol segment from its canonical JSON representation.
func Object(label string, value any) (Segment, error) {
	raw, err := wirejson.Marshal(value)
	if err != nil {
		return Segment{}, err
	}
	canonical, err := wirejson.Canonical(raw)
	if err != nil {
		return Segment{}, err
	}
	return Segment{Label: label, SHA: shortSHA(canonical), Chars: utf8.RuneCountInString(canonical)}, nil
}

func shortSHA(text string) string {
	sum := sha256.Sum256([]byte(text))
	return hex.EncodeToString(sum[:8])
}

const (
	SystemBase   = "system:base"
	SystemAppend = "system:append"
	SystemWire   = "system:wire"
)

func RuleLabel(path string) string  { return "rules:" + path }
func SkillLabel(name string) string { return "skills:" + name }
func ToolLabel(name string) string  { return "tools:" + name }

func HistoryLabel(id, role string) string {
	if id == "" {
		id = "-"
	}
	return "history:" + id + ":" + role
}
