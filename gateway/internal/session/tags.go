package session

import (
	"slices"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func validateTag(tag string) error {
	switch {
	case tag == "":
		return invalidf("invalid tag: %q (expect a non-empty string)", tag)
	case utf8.RuneCountInString(tag) > 64:
		return invalidf("invalid tag %q: too long (%d > 64 chars)", tag, utf8.RuneCountInString(tag))
	case strings.HasPrefix(tag, "-"):
		return invalidf("invalid tag %q: must not start with '-'", tag)
	case !utf8.ValidString(tag):
		return invalidf("invalid tag %q: must be UTF-8 encodable", tag)
	case strings.ContainsFunc(tag, func(r rune) bool { return unicode.IsSpace(r) || unicode.IsControl(r) || r == ',' }):
		return invalidf("invalid tag %q: whitespace / comma / control characters are not allowed", tag)
	}
	return nil
}

func normalizeTags(tags []string) ([]string, error) {
	result := make([]string, 0, len(tags))
	for _, tag := range tags {
		if err := validateTag(tag); err != nil {
			return nil, err
		}
		if !slices.Contains(result, tag) {
			result = append(result, tag)
		}
	}
	return result, nil
}

func cleanTags(tags []string) []string {
	result := make([]string, 0, len(tags))
	for _, tag := range tags {
		if validateTag(tag) == nil && !slices.Contains(result, tag) {
			result = append(result, tag)
		}
	}
	return result
}

func applyTags(meta *storage.Metadata, add, remove []string, now time.Time) (added, removed []string, err error) {
	old := cleanTags(meta.Tags)
	tags := slices.Clone(old)
	for _, tag := range add {
		if !slices.Contains(tags, tag) {
			tags = append(tags, tag)
		}
	}
	tags = slices.DeleteFunc(tags, func(tag string) bool { return slices.Contains(remove, tag) })
	if len(tags) > 64 && len(tags) > len(old) {
		return nil, nil, invalidf("too many session tags (%d > 64)", len(tags))
	}
	added, removed = []string{}, []string{}
	tagMeta := make(map[string]storage.TagMeta, len(tags))
	for _, tag := range tags {
		if !slices.Contains(old, tag) {
			added = append(added, tag)
			tagMeta[tag] = storage.TagMeta{AddedAt: ptr(stamp(now))}
		} else if oldMeta, found := meta.TagMeta[tag]; found {
			tagMeta[tag] = oldMeta
		}
	}
	for _, tag := range old {
		if !slices.Contains(tags, tag) {
			removed = append(removed, tag)
		}
	}
	meta.Tags, meta.TagMeta = tags, tagMeta
	return added, removed, nil
}
