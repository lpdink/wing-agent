package httpapi

import (
	"errors"
	"net/url"
	"strconv"
	"strings"

	"golang.org/x/text/encoding/unicode"
)

// ParseQuery splits fields at ampersands. Blank values and malformed
// percent escapes remain visible to validation.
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

// LastQueryValue distinguishes omitted scalar parameters from explicit blanks.
func LastQueryValue(values url.Values, name string) *string {
	items := values[name]
	if len(items) == 0 {
		return nil
	}
	return &items[len(items)-1]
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

// QueryInt validates a decimal query parameter within the endpoint's limits.
func QueryInt(raw string, min, max int) (int, string) {
	digits, issue := integerField(raw)
	if issue != "" {
		return 0, issue
	}
	limit, err := strconv.ParseInt(digits, 10, 64)
	overflow := errors.Is(err, strconv.ErrRange)
	if limit < int64(min) || overflow && limit < 0 {
		return 0, "Input should be greater than or equal to " + strconv.Itoa(min)
	}
	if limit > int64(max) || overflow {
		return 0, "Input should be less than or equal to " + strconv.Itoa(max)
	}
	return int(limit), ""
}
