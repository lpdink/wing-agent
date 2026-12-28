package conversation

import (
	"bytes"
	"encoding/json"
	"math"
	"strconv"
)

func jsonInteger(raw json.RawMessage) (int64, bool) {
	count, err := strconv.ParseInt(string(bytes.TrimSpace(raw)), 10, 64)
	return count, err == nil
}

// Token counts and compaction totals retain every digit beyond int64.
func exactJSONInteger(raw json.RawMessage) (json.Number, bool) {
	if count, ok := jsonInteger(raw); ok {
		return exactTokenCount(count, ""), true
	}
	_, overflow := tokenCount(json.Number(bytes.TrimSpace(raw)))
	return overflow, overflow != ""
}

func jsonBool(raw json.RawMessage) (bool, bool) {
	switch string(bytes.TrimSpace(raw)) {
	case "true":
		return true, true
	case "false":
		return false, true
	}
	return false, false
}

func jsonFloat(raw json.RawMessage) (float64, bool) {
	value, err := strconv.ParseFloat(string(bytes.TrimSpace(raw)), 64)
	return value, err == nil && finite(value)
}

func finite(value float64) bool {
	return !math.IsInf(value, 0) && !math.IsNaN(value)
}
