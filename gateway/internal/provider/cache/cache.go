// Package cache contains the pure facts shared by context preparation,
// provider projection, and the cache ledger.
package cache

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json/jsontext"
	"strconv"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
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
	quoted, _ := jsontext.AppendQuote(nil, text)
	return Segment{Label: label, SHA: shortSHA(quoted), Chars: utf8.RuneCountInString(text), Src: source}
}

func Fingerprint(segments []Segment) string {
	fp, _ := FingerprintContext(context.Background(), segments)
	return fp
}

// Frame both fields by byte length. A filename can contain colons, pipes and
// even a complete label/digest pair. Keep writes bounded while SQLite is leased.
func FingerprintContext(ctx context.Context, segments []Segment) (string, error) {
	digest := sha256.New()
	for _, segment := range segments {
		for _, part := range [...]string{segment.Label, segment.SHA} {
			_, _ = digest.Write(strconv.AppendInt(nil, int64(len(part)), 10))
			_, _ = digest.Write([]byte{':'})
			for len(part) > 0 {
				if err := ctx.Err(); err != nil {
					return "", err
				}
				n := min(len(part), 32<<10)
				_, _ = digest.Write([]byte(part[:n]))
				part = part[n:]
			}
		}
	}
	return hex.EncodeToString(digest.Sum(nil)[:8]), ctx.Err()
}

// Object uses the order and number tokens sent to the provider. Native maps
// have stable keys on marshal, while ordered schemas and inputs retain theirs.
func Object(label string, value any) (Segment, error) {
	raw, err := wirejson.Marshal(value)
	if err != nil {
		return Segment{}, err
	}
	encoded, err := jsontext.AppendFormat(raw[:0], raw)
	if err != nil {
		return Segment{}, err
	}
	return Segment{Label: label, SHA: shortSHA(encoded), Chars: utf8.RuneCount(encoded)}, nil
}

func shortSHA(text []byte) string {
	sum := sha256.Sum256(text)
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
