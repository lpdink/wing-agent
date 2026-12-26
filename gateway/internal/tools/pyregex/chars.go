package pyregex

import (
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"

	"golang.org/x/text/unicode/runenames"
)

type runeRange struct{ lo, hi rune }

func inRanges(r rune, ranges []runeRange) bool {
	i := sort.Search(len(ranges), func(i int) bool { return ranges[i].hi >= r })
	return i < len(ranges) && ranges[i].lo <= r
}

func IsSpace(r rune) bool { return inRanges(r, spaceRanges[:]) }

func isIdentifier(s string) bool {
	for i, r := range s {
		if i == 0 && !inRanges(r, identifierStartRanges[:]) || i != 0 && !inRanges(r, identifierContinueRanges[:]) {
			return false
		}
	}
	return s != ""
}

func isWord(r rune, fl flags) bool {
	if fl&ascii != 0 {
		return r == '_' || decimal(r) || r >= 'A' && r <= 'Z' || r >= 'a' && r <= 'z'
	}
	return inRanges(r, wordRanges[:])
}

func inCategory(r, category rune, fl flags) bool {
	var match bool
	switch category | 0x20 {
	case 'w':
		match = isWord(r, fl)
	case 'd':
		match = decimal(r)
		if fl&ascii == 0 {
			match = inRanges(r, digitRanges[:])
		}
	case 's':
		match = strings.ContainsRune(" \t\n\r\v\f", r)
		if fl&ascii == 0 {
			match = IsSpace(r)
		}
	}
	return match == (category >= 'a')
}

var lowercase, uppercase = caseTables()

func caseTables() (map[rune]rune, map[rune][]rune) {
	lower := make(map[rune]rune, len(lowercasePairs))
	upper := make(map[rune][]rune, len(lowercasePairs))
	for _, pair := range lowercasePairs {
		lower[pair.lo] = pair.hi
		upper[pair.hi] = append(upper[pair.hi], pair.lo)
	}
	return lower, upper
}

func lower(r rune, fl flags) rune {
	if fl&ascii != 0 {
		if r >= 'A' && r <= 'Z' {
			return r + 'a' - 'A'
		}
	} else if value, ok := lowercase[r]; ok {
		return value
	}
	return r
}

func sameLiteral(pattern, input rune, fl flags) bool {
	if pattern == input {
		return true
	}
	if fl&ignoreCase == 0 {
		return false
	}
	pattern, input = lower(pattern, fl), lower(input, fl)
	return pattern == input || fl&ascii == 0 && slices.Contains(extraCases[pattern], input)
}

func inSet(set []classTerm, r rune, fl flags) bool {
	for _, term := range set {
		if term.category != 0 {
			if inCategory(r, term.category, fl) {
				return true
			}
			continue
		}
		if inSetRange(term, r, fl) {
			return true
		}
	}
	return false
}

func inSetRange(term classTerm, r rune, fl flags) bool {
	if inTerm(term, r) {
		return true
	}
	if fl&ignoreCase == 0 {
		return false
	}
	r = lower(r, fl)
	if inTerm(term, r) {
		return true
	}
	if fl&ascii != 0 {
		return r >= 'a' && r <= 'z' && inTerm(term, r-('a'-'A'))
	}
	if containsUpper(term, r) {
		return true
	}
	for _, variant := range extraCases[r] {
		if inTerm(term, variant) || containsUpper(term, variant) {
			return true
		}
	}
	return false
}

func inTerm(term classTerm, r rune) bool { return r >= term.lo && r <= term.hi }
func containsUpper(term classTerm, r rune) bool {
	return slices.ContainsFunc(uppercase[r], func(upper rune) bool { return inTerm(term, upper) })
}

var unicodeNames = sync.OnceValue(func() map[string]rune {
	names := make(map[string]rune)
	for _, interval := range namedRanges {
		for r := interval.lo; r <= interval.hi; r++ {
			if name := runenames.Name(r); name != "" && name[0] != '<' {
				names[name] = r
			}
		}
	}
	return names
})

func lookupName(name string) (rune, bool) {
	for _, r := range name {
		if r >= 128 {
			return 0, false
		}
	}
	upper := strings.ToUpper(name)
	if suffix, ok := strings.CutPrefix(name, "CJK UNIFIED IDEOGRAPH-"); ok {
		if n, err := strconv.ParseUint(suffix, 16, 32); err == nil && (len(suffix) == 4 || len(suffix) == 5) && suffix == strings.ToUpper(suffix) && inRanges(rune(n), ideographRanges[:]) {
			return rune(n), true
		}
	}
	if suffix, ok := strings.CutPrefix(name, "HANGUL SYLLABLE "); ok {
		return hangulName(suffix)
	}
	if r, ok := nameAliases[upper]; ok {
		return r, true
	}
	r, ok := unicodeNames()[upper]
	return r, ok
}

func hangulName(s string) (rune, bool) {
	const base = 0xac00
	for lead, l := range strings.Split("G GG N D DD R M B BB S SS  J JJ C K T P H", " ") {
		if tail, ok := strings.CutPrefix(s, l); ok {
			for vowel, v := range strings.Fields("A AE YA YAE EO E YEO YE O WA WAE OE YO U WEO WE WI YU EU YI I") {
				if end, ok := strings.CutPrefix(tail, v); ok {
					for trail, t := range strings.Split(" G GG GS N NJ NH D L LG LM LB LS LT LP LH M B BS S SS NG J C K T P H", " ") {
						if end == t {
							return rune(base + (lead*21+vowel)*28 + trail), true
						}
					}
				}
			}
		}
	}
	return 0, false
}
