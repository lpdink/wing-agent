package wake

import (
	"fmt"
	"math"
	"regexp"
	"strconv"
	"strings"
	"time"
)

const specHint = "in:30m | at:2026-03-01T09:00 | every:30m | daily:07:00"

var (
	durationPart = regexp.MustCompile(`^([0-9]+)[\s\p{Zs}]*([smhd])`)
	dailyTime    = regexp.MustCompile(`^([01]?[0-9]|2[0-3]):([0-5][0-9])$`)
)

var units = [...]struct {
	suffix string
	size   int64
}{{"d", 86400}, {"h", 3600}, {"m", 60}, {"s", 1}}

type timerSpec struct {
	kind         string
	text         string
	seconds      int64
	instant      int64
	hour, minute int
}

func (s timerSpec) oneShot() bool { return s.kind == "in" || s.kind == "at" }

func parseSpec(text string, loc *time.Location) (timerSpec, error) {
	kind, body, ok := strings.Cut(strings.TrimSpace(text), ":")
	kind, body = strings.TrimSpace(kind), strings.TrimSpace(body)
	if !ok || body == "" {
		return timerSpec{}, errorf(ErrInvalid, "invalid wake spec %q (expected %s)", text, specHint)
	}
	s := timerSpec{kind: kind}
	switch kind {
	case "in", "every":
		seconds, err := parseDuration(body)
		if err != nil {
			return timerSpec{}, err
		}
		s.seconds = seconds
		s.text = kind + ":" + formatDuration(seconds)
	case "at":
		instant, err := parseAt(body, loc)
		if err != nil {
			return timerSpec{}, errorf(ErrInvalid, "invalid at time %q (expected local ISO, e.g. 2026-03-01T09:00)", body)
		}
		s.instant = instant.UnixMicro() / 1000
		s.text = "at:" + localISO(time.UnixMilli(s.instant).In(loc))
	case "daily":
		parts := dailyTime.FindStringSubmatch(body)
		if parts == nil {
			return timerSpec{}, errorf(ErrInvalid, "invalid daily time %q (expected HH:MM, 24h)", body)
		}
		s.hour, _ = strconv.Atoi(parts[1])
		s.minute, _ = strconv.Atoi(parts[2])
		s.text = fmt.Sprintf("daily:%02d:%02d", s.hour, s.minute)
	default:
		return timerSpec{}, errorf(ErrInvalid, "unknown wake spec kind %q (expected %s)", kind, specHint)
	}
	return s, nil
}

func parseDuration(text string) (int64, error) {
	var total int64
	for rest := text; rest != ""; {
		parts := durationPart.FindStringSubmatch(rest)
		if parts == nil {
			return 0, errorf(ErrInvalid, "invalid duration %q (expected e.g. 30s / 10m / 2h / 1d / 1h30m)", text)
		}
		amount, err := strconv.ParseInt(parts[1], 10, 64)
		for _, unit := range units {
			if unit.suffix == parts[2] {
				if err != nil || amount > (math.MaxInt64/1000-total)/unit.size {
					return 0, errorf(ErrInvalid, "duration is too large: %q", text)
				}
				total += amount * unit.size
				break
			}
		}
		rest = rest[len(parts[0]):]
	}
	if total == 0 {
		return 0, errorf(ErrInvalid, "duration must be > 0, got %q", text)
	}
	return total, nil
}

func formatDuration(seconds int64) string {
	var text strings.Builder
	for _, unit := range units {
		if amount := seconds / unit.size; amount > 0 {
			text.WriteString(strconv.FormatInt(amount, 10))
			text.WriteString(unit.suffix)
			seconds %= unit.size
		}
	}
	return text.String()
}

func parseAt(text string, loc *time.Location) (time.Time, error) {
	text = strings.Replace(text, " ", "T", 1)
	for _, layout := range []string{time.RFC3339Nano, "2006-01-02T15:04Z07:00", "2006-01-02T15:04:05", "2006-01-02T15:04", "2006-01-02"} {
		t, err := time.ParseInLocation(layout, text, loc)
		if err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("invalid ISO time %q", text)
}

func (s timerSpec) first(now time.Time) (int64, error) {
	if s.kind == "at" {
		return s.instant, nil
	}
	return s.next(now)
}

func (s timerSpec) next(now time.Time) (int64, error) {
	switch s.kind {
	case "daily":
		wall := time.Date(now.Year(), now.Month(), now.Day(), s.hour, s.minute, 0, 0, now.Location())
		if !wall.After(now) {
			wall = wall.AddDate(0, 0, 1)
		}
		return wall.UnixMilli(), nil
	case "in", "every":
		ms := now.UnixMilli()
		if ms > math.MaxInt64-s.seconds*1000 {
			return 0, errorf(ErrInvalid, "duration is too large: %q", s.text)
		}
		return ms + s.seconds*1000, nil
	default:
		return now.UnixMilli(), nil
	}
}
