package httpapi

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strconv"
	"unicode/utf8"
)

const (
	SoftFrameBytes = 8 << 20
	HardFrameBytes = 16 << 20
	queueBytes     = 128 << 20
)

// Event carries an application event already projected to its public JSON shape.
// The value must have the corresponding type field. The sender serializes Value
// before returning, after which the caller may reuse it.
type Event struct {
	Type  string
	Value any
}

type chunk struct {
	Type   string `json:"type"`
	ID     string `json:"id"`
	Index  int    `json:"index"`
	Count  int    `json:"count"`
	OfType string `json:"of_type"`
	Data   string `json:"data"`
}

func randomID() string {
	var id [16]byte
	_, _ = rand.Read(id[:])
	return hex.EncodeToString(id[:])
}

func eventFrames(raw []byte, kind string) ([][]byte, error) {
	return splitEventFrames(raw, kind, SoftFrameBytes, randomID)
}

func splitEventFrames(raw []byte, kind string, soft int, nextID func() string) ([][]byte, error) {
	if len(raw) <= soft {
		return [][]byte{raw}, nil
	}
	if len(raw) > queueBytes {
		return nil, errQueueFull
	}
	frame := chunk{Type: "_chunk", ID: nextID(), OfType: kind, Index: len(raw), Count: len(raw)}
	header, err := encodeJSON(frame)
	if err != nil {
		return nil, err
	}
	budget := soft - len(header)
	if budget < 6 {
		return nil, errors.New("WebSocket event type exceeds frame budget")
	}
	var ends []int
	used := 0
	for i := 0; i < len(raw); {
		r, size := utf8.DecodeRune(raw[i:])
		cost := size
		switch r {
		case '\\', '"', '\b', '\f', '\n', '\r', '\t':
			cost = 2
		case '\u2028', '\u2029':
			cost = 6
		default:
			if r < 0x20 || (r == utf8.RuneError && size == 1) {
				cost = 6
			}
		}
		if used+cost > budget {
			ends = append(ends, i)
			used = 0
		}
		used += cost
		i += size
	}
	ends = append(ends, len(raw))
	frames := make([][]byte, 0, len(ends))
	frame.Count = len(ends)
	start := 0
	for index, end := range ends {
		frame.Index, frame.Data = index, string(raw[start:end])
		encoded, err := encodeJSON(frame)
		if err != nil {
			return nil, err
		}
		frames = append(frames, encoded)
		start = end
	}
	return frames, nil
}

// invalidUnicode locates a string JSON would decode by silently replacing invalid
// UTF-8 or an unpaired surrogate. The input has already passed JSON syntax checks.
func invalidUnicode(raw []byte) bool {
	if !utf8.Valid(raw) {
		return true
	}
	for i := 0; i+5 < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		if raw[i+1] != 'u' {
			i++
			continue
		}
		value, _ := strconv.ParseUint(string(raw[i+2:i+6]), 16, 16)
		i += 5
		switch {
		case 0xdc00 <= value && value <= 0xdfff:
			return true
		case 0xd800 <= value && value <= 0xdbff:
			if i+6 >= len(raw) || raw[i+1] != '\\' || raw[i+2] != 'u' {
				return true
			}
			low, _ := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
			if low < 0xdc00 || low > 0xdfff {
				return true
			}
			i += 6
		}
	}
	return false
}

func unicodeField(raw json.RawMessage, path string) string {
	if !invalidUnicode(raw) {
		return ""
	}
	var object map[string]json.RawMessage
	if json.Unmarshal(raw, &object) == nil && object != nil {
		for key, value := range object {
			next := key
			if path != "" {
				next = path + "." + key
			}
			if field := unicodeField(value, next); field != "" {
				return field
			}
		}
	}
	var array []json.RawMessage
	if json.Unmarshal(raw, &array) == nil {
		for i, value := range array {
			if field := unicodeField(value, path+"["+strconv.Itoa(i)+"]"); field != "" {
				return field
			}
		}
	}
	if path == "" {
		return "input"
	}
	return path
}
