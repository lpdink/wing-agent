package wake

import (
	"fmt"
	"math"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode"
)

const specHint = "in:30m | at:2026-03-01T09:00 | every:30m | daily:07:00"

var (
	durationPart = regexp.MustCompile(`^(\p{Nd}+)[\s\p{Z}\x{000b}\x{001c}-\x{001f}\x{0085}]*([smhd])`)
	dailyTime    = regexp.MustCompile(`^([01]?\p{Nd}|2[0-3]):([0-5]\p{Nd})$`)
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
		s.instant = int64((float64(instant.Unix()) + float64(instant.Nanosecond())/1e9) * 1000)
		s.text = "at:" + localISO(time.UnixMilli(s.instant).In(loc))
	case "daily":
		parts := dailyTime.FindStringSubmatch(body)
		if parts == nil {
			return timerSpec{}, errorf(ErrInvalid, "invalid daily time %q (expected HH:MM, 24h)", body)
		}
		s.hour, _ = strconv.Atoi(asciiDigits(parts[1]))
		s.minute, _ = strconv.Atoi(asciiDigits(parts[2]))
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
		amount, err := strconv.ParseInt(asciiDigits(parts[1]), 10, 64)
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

func asciiDigits(text string) string {
	return strings.Map(func(r rune) rune {
		if r < 128 {
			return r
		}
		for _, digit := range unicode.Digit.R16 {
			if r >= rune(digit.Lo) && r <= rune(digit.Hi) {
				return '0' + (r-rune(digit.Lo))/rune(digit.Stride)%10
			}
		}
		for _, digit := range unicode.Digit.R32 {
			if r >= rune(digit.Lo) && r <= rune(digit.Hi) {
				return '0' + (r-rune(digit.Lo))/rune(digit.Stride)%10
			}
		}
		return r
	}, text)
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
		wall := time.Date(now.Year(), now.Month(), now.Day(), s.hour, s.minute, 0, 0, time.UTC)
		if now.Hour()*60+now.Minute() >= s.hour*60+s.minute {
			wall = wall.AddDate(0, 0, 1)
		}
		loc := now.Location()
		target := localWall(wall, loc)
		if !target.After(now) {
			// During the repeated hour the first occurrence may have passed
			// even though the wall clock has not reached the requested HH:MM.
			_, offset := wall.Add(24 * time.Hour).In(loc).Zone()
			target = wall.Add(-time.Duration(offset) * time.Second)
			if !target.After(now) {
				target = localWall(wall.AddDate(0, 0, 1), loc)
			}
		}
		return target.UnixMilli(), nil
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
