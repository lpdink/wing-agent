package observability

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

type catalogStamp struct {
	ms   int64
	text string
}

// Parse the historical calendar/basic/ISO-week forms accepted by Python's
// datetime.fromisoformat. Parse a naive clock in UTC to retain its wall fields
// independently of the local offset used when calculating the epoch.
var catalogWeekDate = regexp.MustCompile(`^([0-9]{4})(?:-W([0-9]{2})(?:-([1-7]))?|W([0-9]{2})([1-7])?)`)
var catalogClock = regexp.MustCompile(`^[0-9]{2}(?:(?::[0-9]{2}){1,2}|[0-9]{2}(?:[0-9]{2})?)?(?:[.,][0-9]+)?$`)

func parseCatalogTime(raw string, location *time.Location) (catalogStamp, bool) {
	day, rest, ok := splitCatalogDate(raw)
	if !ok || day.Year() < 1 || day.Year() > 9999 {
		return catalogStamp{}, false
	}
	if rest == "" {
		return localCatalogStamp(day, location), true
	}
	_, separator := utf8.DecodeRuneInString(rest)
	clock, offset, aware := splitCatalogClock(rest[separator:])
	wallTime, ok := parseCatalogClock(clock, false)
	if !ok {
		return catalogStamp{}, false
	}
	wall := day.Add(wallTime)
	if !aware {
		return localCatalogStamp(wall, location), true
	}
	zone, ok := parseCatalogOffset(offset)
	if !ok {
		return catalogStamp{}, false
	}
	_, text := timestamp(wall)
	ms, _ := timestamp(wall.Add(-zone))
	return catalogStamp{ms: ms, text: text + formatCatalogOffset(zone)}, true
}

func splitCatalogDate(raw string) (time.Time, string, bool) {
	if match := catalogWeekDate.FindStringSubmatch(raw); match != nil {
		year, _ := strconv.Atoi(match[1])
		week, weekday := match[2], match[3]
		if week == "" {
			week, weekday = match[4], match[5]
		}
		weekNumber, _ := strconv.Atoi(week)
		weekdayNumber := 1
		if weekday != "" {
			weekdayNumber, _ = strconv.Atoi(weekday)
		}
		// Jan 4 is always in the first ISO week. Reject a nonexistent week 53.
		jan4 := time.Date(year, time.January, 4, 0, 0, 0, 0, time.UTC)
		monday := jan4.AddDate(0, 0, -(int(jan4.Weekday())+6)%7)
		day := monday.AddDate(0, 0, (weekNumber-1)*7+weekdayNumber-1)
		actualYear, actualWeek := day.ISOWeek()
		return day, raw[len(match[0]):], year > 0 && actualYear == year && actualWeek == weekNumber
	}
	for _, layout := range []string{time.DateOnly, "20060102"} {
		if len(raw) >= len(layout) {
			if day, err := time.Parse(layout, raw[:len(layout)]); err == nil {
				return day, raw[len(layout):], true
			}
		}
	}
	return time.Time{}, "", false
}

func splitCatalogClock(raw string) (clock, offset string, aware bool) {
	if index := strings.IndexAny(raw, "Z+-"); index >= 0 {
		return raw[:index], raw[index:], true
	}
	return raw, "", false
}

func parseCatalogClock(raw string, offset bool) (time.Duration, bool) {
	if !catalogClock.MatchString(raw) {
		return 0, false
	}
	whole, fraction := raw, ""
	if point := strings.IndexAny(raw, ".,"); point >= 0 {
		whole, fraction = raw[:point], raw[point+1:]
	}
	whole = strings.ReplaceAll(whole, ":", "")
	hour, _ := strconv.Atoi(whole[:2])
	var minute, second int
	if len(whole) >= 4 {
		minute, _ = strconv.Atoi(whole[2:4])
	}
	if len(whole) == 6 {
		second, _ = strconv.Atoi(whole[4:])
	}
	if !offset && (hour >= 24 || minute >= 60 || second >= 60) {
		return 0, false
	}
	micros, _ := strconv.Atoi((fraction + "000000")[:6])
	if offset && hour == 0 && minute == 0 && second == 0 {
		// Python treats an all-zero whole-second offset as UTC.
		return 0, true
	}
	return time.Duration(hour)*time.Hour + time.Duration(minute)*time.Minute + time.Duration(second)*time.Second +
		time.Duration(micros)*time.Microsecond, true
}

func parseCatalogOffset(raw string) (time.Duration, bool) {
	if raw == "Z" {
		return 0, true
	}
	if raw[0] != '+' && raw[0] != '-' {
		return 0, false
	}
	offset, ok := parseCatalogClock(raw[1:], true)
	if raw[0] == '-' {
		offset = -offset
	}
	return offset, ok && offset > -24*time.Hour && offset < 24*time.Hour
}

func formatCatalogOffset(offset time.Duration) string {
	sign := '+'
	if offset < 0 {
		sign, offset = '-', -offset
	}
	text := fmt.Sprintf("%c%02d:%02d", sign, offset/time.Hour, offset%time.Hour/time.Minute)
	if remainder := offset % time.Minute; remainder != 0 {
		text += fmt.Sprintf(":%02d", remainder/time.Second)
		if micros := remainder % time.Second / time.Microsecond; micros != 0 {
			text += fmt.Sprintf(".%06d", micros)
		}
	}
	return text
}

func localCatalogStamp(wall time.Time, location *time.Location) catalogStamp {
	_, text := timestamp(wall)
	// Python's naive datetime uses fold=0. In an overlap choose the earlier
	// matching instant. In a gap map the missing clock via the pre-transition offset.
	var chosen time.Time
	first := wall.Add(-24 * time.Hour).In(location)
	end := wall.Add(24 * time.Hour)
	for zone := first; ; {
		_, offset := zone.Zone()
		candidate := wall.Add(-time.Duration(offset) * time.Second)
		_, actual := candidate.In(location).Zone()
		if actual == offset && (chosen.IsZero() || candidate.Before(chosen)) {
			chosen = candidate
		}
		_, transition := zone.ZoneBounds()
		if transition.IsZero() || transition.After(end) {
			break
		}
		zone = transition.In(location)
		_, nextOffset := zone.Zone()
		if nextOffset > offset && !wall.Before(transition.Add(time.Duration(offset)*time.Second)) &&
			wall.Before(transition.Add(time.Duration(nextOffset)*time.Second)) {
			chosen = candidate
			break
		}
	}
	ms, _ := timestamp(chosen)
	return catalogStamp{ms: ms, text: text}
}
