package storage

import (
	"bytes"
	"encoding/json"
	"strconv"
	"unicode/utf8"
)

// historyObject accepts the non-finite numbers emitted by Python's raw log
// writer. Null is how its typed message writer serializes the same values.
// Keep the record and its links readable as standard JSON for Go consumers.
func historyObject(raw []byte) json.RawMessage {
	raw = bytes.Trim(raw, " \t\r\n")
	if len(raw) == 0 || raw[0] != '{' || !utf8.Valid(raw) {
		return nil
	}
	if json.Valid(raw) {
		return raw
	}
	var normalized []byte
	var quoted bool
	start := 0
	for i := 0; i < len(raw); i++ {
		switch raw[i] {
		case '"':
			quoted = !quoted
		case '\\':
			if quoted {
				i++
			}
		default:
			if quoted {
				continue
			}
			for _, token := range []string{"NaN", "Infinity", "-Infinity"} {
				if !bytes.HasPrefix(raw[i:], []byte(token)) {
					continue
				}
				normalized = append(normalized, raw[start:i]...)
				normalized = append(normalized, "null"...)
				i += len(token) - 1
				start = i + 1
				break
			}
		}
	}
	if start != 0 {
		normalized = append(normalized, raw[start:]...)
		if json.Valid(normalized) {
			return normalized
		}
	}
	return nil
}

// validUnicodeEscapes rejects isolated surrogate escapes before writing a raw
// record. The JSON syntax has already been validated by the caller.
func validUnicodeEscapes(raw []byte) bool {
	for i := 0; i+1 < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		i++
		if raw[i] != 'u' {
			continue
		}
		code, _ := strconv.ParseUint(string(raw[i+1:i+5]), 16, 16)
		i += 4
		if code >= 0xdc00 && code <= 0xdfff {
			return false
		}
		if code < 0xd800 || code > 0xdbff {
			continue
		}
		if i+6 >= len(raw) || raw[i+1] != '\\' || raw[i+2] != 'u' {
			return false
		}
		trailing, _ := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
		if trailing < 0xdc00 || trailing > 0xdfff {
			return false
		}
		i += 6
	}
	return true
}
