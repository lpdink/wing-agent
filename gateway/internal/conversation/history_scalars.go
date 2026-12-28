package conversation

import (
	"bytes"
	"encoding/json"
	"math"
	"math/big"
	"strconv"
	"strings"
)

// History rows can contain quoted counters, integral decimals and booleans.
func jsonInteger(raw json.RawMessage) (int64, bool) {
	if bytes.Equal(raw, []byte("true")) {
		return 1, true
	}
	if bytes.Equal(raw, []byte("false")) {
		return 0, true
	}
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		var value string
		if json.Unmarshal(raw, &value) != nil {
			return 0, false
		}
		text = trimSpace(value)
	}
	if integer, err := strconv.ParseInt(text, 10, 64); err == nil {
		return integer, true
	}
	if len(text) == 0 || len(text) > 128 || !strings.ContainsAny(text, ".eE") {
		return 0, false
	}
	if exponent := strings.IndexAny(text, "eE"); exponent != -1 {
		power, err := strconv.Atoi(text[exponent+1:])
		if err != nil || power < -128 || power > 128 {
			return 0, false
		}
	}
	// SetString also admits fractions and hexadecimal numbers.
	if strings.ContainsAny(text, "/xXpP") {
		return 0, false
	}
	if value, ok := new(big.Rat).SetString(text); ok && value.IsInt() && value.Num().IsInt64() {
		return value.Num().Int64(), true
	}
	return 0, false
}

// exactJSONInteger also accepts decimal JSON integers beyond int64. The
// bounded decoder handles the same legacy coercions for small values.
func exactJSONInteger(raw json.RawMessage) (json.Number, bool) {
	raw = bytes.TrimSpace(raw)
	if count, ok := jsonInteger(raw); ok {
		return exactTokenCount(count, ""), true
	}
	_, overflow := tokenCount(json.Number(raw))
	return overflow, overflow != ""
}

func jsonBool(raw json.RawMessage) (bool, bool) {
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		if json.Unmarshal(raw, &text) != nil {
			return false, false
		}
	}
	switch strings.ToLower(text) {
	case "true", "1", "t", "yes", "y", "on":
		return true, true
	case "false", "0", "f", "no", "n", "off":
		return false, true
	}
	return false, false
}

func jsonFloat(raw json.RawMessage) (float64, bool) {
	if bytes.Equal(raw, []byte("true")) {
		return 1, true
	}
	if bytes.Equal(raw, []byte("false")) {
		return 0, true
	}
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		if json.Unmarshal(raw, &text) != nil {
			return 0, false
		}
		text = trimSpace(text)
	}
	value, err := strconv.ParseFloat(text, 64)
	return value, err == nil && finite(value)
}

func finite(value float64) bool {
	return !math.IsInf(value, 0) && !math.IsNaN(value)
}
