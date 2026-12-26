package httpapi

import (
	"net/url"
	"regexp"
	"strconv"
	"strings"

	"golang.org/x/text/encoding/unicode"
)

// ParseQuery follows Starlette query semantics. Ampersands split fields, and
// blank values and malformed percent escapes remain visible to validation.
func ParseQuery(raw string) url.Values {
	query := make(url.Values)
	for field := range strings.SplitSeq(raw, "&") {
		if field == "" {
			continue
		}
		key, value, _ := strings.Cut(field, "=")
		query.Add(unescapeQuery(key), unescapeQuery(value))
	}
	return query
}

func unescapeQuery(raw string) string {
	decoded, err := url.QueryUnescape(raw)
	if err != nil {
		// Decode valid escapes while retaining malformed percent sequences.
		var value strings.Builder
		value.Grow(len(raw))
		for i := 0; i < len(raw); i++ {
			switch raw[i] {
			case '+':
				value.WriteByte(' ')
			case '%':
				if i+2 < len(raw) {
					if b, err := strconv.ParseUint(raw[i+1:i+3], 16, 8); err == nil {
						value.WriteByte(byte(b))
						i += 2
						continue
					}
				}
				value.WriteByte('%')
			default:
				value.WriteByte(raw[i])
			}
		}
		decoded = value.String()
	}
	// The query decoder replaces malformed UTF-8 sequences, including a
	// partial multibyte character at the end of a percent-encoded value.
	decoded, _ = unicode.UTF8.NewDecoder().String(decoded)
	return decoded
}

// Match the query integer coercion used by FastAPI, including string numbers
// with a zero fractional part or digit separators.
var queryIntegerSyntax = regexp.MustCompile(`^[+-]?[0-9]+(_[0-9]+)*(\.0+)?$`)

// QueryInt coerces a query string as FastAPI does and returns its validation detail.
func QueryInt(raw string, min, max int) (int, string) {
	raw = strings.TrimSpace(raw)
	const invalidInteger = "Input should be a valid integer, unable to parse string as an integer"
	integer, _, _ := strings.Cut(raw, ".")
	unsigned := strings.TrimLeft(strings.TrimPrefix(strings.TrimPrefix(integer, "+"), "-"), "0")
	const maxDigits = 4300
	digits := 0
	for digits < len(unsigned) && unsigned[digits] >= '0' && unsigned[digits] <= '9' {
		if digits == maxDigits {
			return 0, "Unable to parse input string as an integer, exceeded maximum size"
		}
		digits++
	}
	if !queryIntegerSyntax.MatchString(raw) {
		return 0, invalidInteger
	}
	clean := strings.ReplaceAll(integer, "_", "")
	significant := strings.TrimLeft(strings.TrimPrefix(strings.TrimPrefix(clean, "+"), "-"), "0")
	if len(significant) > maxDigits {
		return 0, invalidInteger
	}
	limit, _ := strconv.ParseInt(clean, 10, 64)
	if limit < int64(min) {
		return 0, "Input should be greater than or equal to " + strconv.Itoa(min)
	}
	if limit > int64(max) {
		return 0, "Input should be less than or equal to " + strconv.Itoa(max)
	}
	return int(limit), ""
}
