package provider

import "github.com/lpdink/wing-agent/gateway/internal/provider/cache"

// CacheSource is captured while loading a rule or skill.
type CacheSource = cache.Source

// CacheSegment describes one ordered prefix segment for the cache ledger.
type CacheSegment = cache.Segment

func TextSegment(label, text string, source *CacheSource) CacheSegment {
	return cache.Text(label, text, source)
}

func Fingerprint(segments []CacheSegment) string { return cache.Fingerprint(segments) }

func objectSegment(out []CacheSegment, label string, value any) []CacheSegment {
	segment, err := cache.Object(label, value)
	if err != nil {
		return out
	}
	return append(out, segment)
}
