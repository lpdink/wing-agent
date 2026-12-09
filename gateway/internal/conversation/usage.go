package conversation

import (
	"encoding/json"
	"errors"
	"strconv"
	"strings"
)

// SetTokenCounts stores exact integer counts. Individual counts outside the
// int64 range are exposed to calculation and counters as zero. A missing
// count is zero, and noninteger inputs are ignored.
func (u *Usage) SetTokenCounts(prompt, completion, cached json.Number) {
	u.PromptTokens, u.promptTokenOverflow = tokenCount(prompt)
	u.CompletionTokens, u.completionTokenOverflow = tokenCount(completion)
	u.CachedTokens, u.cachedTokenOverflow = tokenCount(cached)
}

// PromptTokenCount returns the exact count as a JSON integer, including any
// count too large for PromptTokens. Use it when projecting protocol output.
func (u Usage) PromptTokenCount() json.Number {
	return exactTokenCount(u.PromptTokens, u.promptTokenOverflow)
}

// CompletionTokenCount returns the exact completion count as a JSON integer.
func (u Usage) CompletionTokenCount() json.Number {
	return exactTokenCount(u.CompletionTokens, u.completionTokenOverflow)
}

// CachedTokenCount returns the exact cached count as a JSON integer.
func (u Usage) CachedTokenCount() json.Number {
	return exactTokenCount(u.CachedTokens, u.cachedTokenOverflow)
}

// HasTokenCounts reports any nonzero count, including counts outside int64.
func (u Usage) HasTokenCounts() bool {
	return u.PromptTokens != 0 || u.CompletionTokens != 0 || u.CachedTokens != 0 ||
		u.promptTokenOverflow != "" || u.completionTokenOverflow != "" || u.cachedTokenOverflow != ""
}

func tokenCount(number json.Number) (int64, json.Number) {
	count, err := number.Int64()
	if err == nil {
		return count, ""
	}
	if errors.Is(err, strconv.ErrRange) {
		digits := strings.TrimPrefix(number.String(), "-")
		if digits != "" && digits[0] != '0' && strings.IndexFunc(digits, func(r rune) bool { return r < '0' || r > '9' }) == -1 {
			return 0, number
		}
	}
	return 0, ""
}

func exactTokenCount(count int64, overflow json.Number) json.Number {
	if overflow != "" {
		return overflow
	}
	return json.Number(strconv.FormatInt(count, 10))
}
