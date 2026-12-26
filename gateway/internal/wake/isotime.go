package wake

import (
	"errors"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

var (
	calendarDate = regexp.MustCompile(`^(\d{4})(?:-(\d{2})-(\d{2})|(\d{2})(\d{2}))`)
	weekDate     = regexp.MustCompile(`^(\d{4})(?:-W(\d{2})(?:-([1-7]))?|W(\d{2})([1-7])?)`)
	isoClock     = regexp.MustCompile(`^(\d{2})(?::(\d{2})(?::(\d{2}))?|(\d{2})(\d{2})?)?(?:[.,](\d+))?$`)
	errISO       = errors.New("invalid ISO datetime")
)

// parseAt accepts the ISO calendar and week forms consumed by the original
// gateway, including basic forms, a single date/time separator, and offsets.
func parseAt(text string, loc *time.Location) (time.Time, error) {
	date, rest, err := parseISODate(text)
	if err != nil {
		return time.Time{}, err
	}
	if rest == "" {
		return localWall(date, loc), nil
	}
	_, sep := utf8.DecodeRuneInString(rest)
	rest = rest[sep:]
	clock, zone := rest, ""
	if i := strings.IndexAny(rest, "+-Z"); i >= 0 {
		clock, zone = rest[:i], rest[i:]
	}
	h, m, s, ns, ok := clockParts(clock)
	if !ok || h > 23 || m > 59 || s > 59 {
		return time.Time{}, errISO
	}
	wall := time.Date(date.Year(), date.Month(), date.Day(), h, m, s, ns, time.UTC)
	switch zone {
	case "":
		return localWall(wall, loc), nil
	case "Z":
		return wall, nil
	}
	if zone[0] != '+' && zone[0] != '-' {
		return time.Time{}, errISO
	}
	h, m, s, ns, ok = clockParts(zone[1:])
	offset := time.Duration(h*3600+m*60+s)*time.Second + time.Duration(ns)
	if !ok || offset >= 24*time.Hour {
		return time.Time{}, errISO
	}
	if h == 0 && m == 0 && s == 0 {
		offset = 0
	}
	if zone[0] == '-' {
		offset = -offset
	}
	return wall.Add(-offset), nil
}

func parseISODate(text string) (time.Time, string, error) {
	if p := calendarDate.FindStringSubmatch(text); p != nil {
		year := digits(p[1])
		month, day := time.Month(digits(p[2]+p[4])), digits(p[3]+p[5])
		date := time.Date(year, month, day, 0, 0, 0, 0, time.UTC)
		if year == 0 || date.Year() != year || date.Month() != month || date.Day() != day {
			return time.Time{}, "", errISO
		}
		return date, text[len(p[0]):], nil
	}
	if p := weekDate.FindStringSubmatch(text); p != nil {
		year, week, weekday := digits(p[1]), digits(p[2]+p[4]), max(1, digits(p[3]+p[5]))
		jan4 := time.Date(year, time.January, 4, 0, 0, 0, 0, time.UTC)
		monday := jan4.AddDate(0, 0, -(int(jan4.Weekday())+6)%7)
		date := monday.AddDate(0, 0, (week-1)*7+weekday-1)
		if y, w := date.ISOWeek(); year == 0 || date.Year() > 9999 || y != year || w != week {
			return time.Time{}, "", errISO
		}
		return date, text[len(p[0]):], nil
	}
	return time.Time{}, "", errISO
}

func clockParts(text string) (hour, minute, second, nanos int, ok bool) {
	p := isoClock.FindStringSubmatch(text)
	if p == nil {
		return 0, 0, 0, 0, false
	}
	fraction := p[6] + "000000"
	return digits(p[1]), digits(p[2] + p[4]), digits(p[3] + p[5]), digits(fraction[:6]) * 1000, true
}

func digits(text string) int {
	n, _ := strconv.Atoi(text)
	return n
}

// localWall interprets UTC calendar fields in loc. A folded wall time chooses
// its first occurrence. A skipped wall time uses the pre-transition offset,
// which moves the resulting instant forward across the gap.
func localWall(wall time.Time, loc *time.Location) time.Time {
	_, earlier := wall.Add(-24 * time.Hour).In(loc).Zone()
	_, later := wall.Add(24 * time.Hour).In(loc).Zone()
	first := wall.Add(-time.Duration(earlier) * time.Second)
	second := wall.Add(-time.Duration(later) * time.Second)
	_, firstOffset := first.In(loc).Zone()
	_, secondOffset := second.In(loc).Zone()
	switch {
	case firstOffset == earlier && secondOffset == later && second.Before(first):
		return second.In(loc)
	case firstOffset != earlier && secondOffset == later:
		return second.In(loc)
	default:
		return first.In(loc)
	}
}
