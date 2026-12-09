package provider

import (
	"crypto/sha256"
	"encoding/hex"
	"strings"
	"unicode/utf8"
)

// CacheSource is captured by conversation while loading a rule or skill.
type CacheSource struct {
	Path  string  `json:"path"`
	MTime *string `json:"mtime,omitempty"`
	Size  *int64  `json:"size,omitempty"`
}

// CacheSegment describes one ordered prefix segment for the cache ledger.
type CacheSegment struct {
	Label string       `json:"label"`
	SHA   string       `json:"sha"`
	Chars int          `json:"chars"`
	Src   *CacheSource `json:"src,omitempty"`
}

func TextSegment(label, text string, source *CacheSource) CacheSegment {
	var quoted strings.Builder
	writeJSONString(&quoted, text)
	return CacheSegment{Label: label, SHA: shortSHA(quoted.String()), Chars: utf8.RuneCountInString(text), Src: source}
}

func Fingerprint(segments []CacheSegment) string {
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

func objectSegment(out []CacheSegment, label string, value any) []CacheSegment {
	raw, err := marshalJSON(value)
	if err != nil {
		return out
	}
	canonical, err := formatJSON(raw, true)
	if err != nil {
		return out
	}
	return append(out, CacheSegment{Label: label, SHA: shortSHA(canonical), Chars: utf8.RuneCountInString(canonical)})
}

func shortSHA(text string) string {
	sum := sha256.Sum256([]byte(text))
	return hex.EncodeToString(sum[:8])
}
