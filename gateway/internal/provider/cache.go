package provider

import (
	"maps"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

// CacheSource is captured while loading a rule or skill.
type CacheSource = cache.Source

// CacheSegment describes one ordered prefix segment for the cache ledger.
type CacheSegment = cache.Segment

func TextSegment(label, text string, source *CacheSource) CacheSegment {
	return cache.Text(label, text, source)
}

func Fingerprint(segments []CacheSegment) string { return cache.Fingerprint(segments) }

func objectSegment(out []CacheSegment, label string, value any) ([]CacheSegment, error) {
	segment, err := cache.Object(label, value)
	if err != nil {
		return nil, err
	}
	return append(out, segment), nil
}

// Route and effective model options qualify the prefix without adding to the
// system text cost. Stream transport and moving cache markers are excluded.
func (m *Min) systemSegment(body object, messages []object, declaredTools bool) (CacheSegment, error) {
	options := maps.Clone(body)
	delete(options, "messages")
	delete(options, "stream")
	delete(options, "stream_options")
	if declaredTools {
		delete(options, "tools")
	}
	var system any = body["system"]
	if m.config.Protocol == Anthropic {
		delete(options, "system")
	} else {
		systems := []object{}
		for index, msg := range messages {
			if msg["role"] == conversation.RoleSystem {
				if index != len(systems) {
					// A mid-conversation system message also depends on its position.
					msg = object{"index": index, "message": msg}
				}
				systems = append(systems, msg)
			}
		}
		system = systems
	}
	part, err := cache.Object(cache.SystemWire, system)
	if err != nil {
		return CacheSegment{}, err
	}
	identity := []any{m.config.Name, m.config.Protocol, m.endpoint, options, part.SHA}
	if m.config.Protocol == Anthropic {
		identity = append(identity, m.config.AnthropicVersion)
	}
	qualified, err := cache.Object(cache.SystemWire, identity)
	if err != nil {
		return CacheSegment{}, err
	}
	part.SHA = qualified.SHA
	return part, nil
}
