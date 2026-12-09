package conversation

import (
	"encoding/json"
	"math"
	"strconv"
	"strings"
	"time"
)

func normalizeEventTime(raw json.RawMessage) (string, bool) {
	if absent(raw) || string(raw) == "true" || string(raw) == "false" {
		return "", false
	}
	var text string
	if json.Unmarshal(raw, &text) != nil {
		text = string(raw)
	}
	if value, err := strconv.ParseFloat(text, 64); err == nil && finite(value) {
		if math.Abs(value) > 2e10 {
			value /= 1000
		}
		if value >= -62135596800 && value < 253402300800 {
			seconds, fraction := math.Modf(value)
			stamp := time.Unix(int64(seconds), int64(math.Round(fraction*1e6))*1000).UTC()
			if stamp.Year() <= 9999 {
				return stamp.Format("2006-01-02T15:04:05.999999Z07:00"), true
			}
		}
		return "", false
	}
	if len(text) > 10 && strings.ContainsRune("Tt _", rune(text[10])) {
		text = text[:10] + "T" + text[11:]
	}
	if strings.HasSuffix(text, "z") {
		text = text[:len(text)-1] + "Z"
	}
	for _, layout := range []string{
		time.RFC3339Nano, "2006-01-02T15:04:05Z0700", "2006-01-02T15:04Z07:00", "2006-01-02T15:04Z0700",
		"2006-01-02T15:04:05", "2006-01-02T15:04", "2006-01-02",
	} {
		stamp, err := time.Parse(layout, text)
		if err != nil || stamp.Year() < 1 {
			continue
		}
		format := "2006-01-02T15:04:05"
		if stamp.Nanosecond()/1000 != 0 {
			format += ".000000"
		}
		if strings.Contains(layout, "Z07") {
			format += "Z07:00"
		}
		return stamp.Format(format), true
	}
	return "", false
}
