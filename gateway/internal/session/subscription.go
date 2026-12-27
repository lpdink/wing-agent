package session

import (
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

var knownEventKinds = conversation.EventKinds()

type kindFilter map[string]struct{}

func normalizeKinds(kinds []string) (kindFilter, error) {
	if kinds == nil {
		return nil, nil
	}
	filter := make(kindFilter, len(kinds))
	var unknown []string
	for _, kind := range kinds {
		if _, found := slices.BinarySearch(knownEventKinds, kind); !found {
			unknown = append(unknown, kind)
		}
		filter[kind] = struct{}{}
	}
	if len(unknown) > 0 {
		slices.Sort(unknown)
		return nil, invalidf("unknown event kind(s): %s (known: %s)",
			strings.Join(slices.Compact(unknown), ", "), strings.Join(knownEventKinds, ", "))
	}
	return filter, nil
}

func (f kindFilter) wrap(send Send) Send {
	if f == nil {
		return send
	}
	return func(events ...Event) bool {
		if len(events) == 1 {
			_, ok := f[events[0].Type]
			return !ok || send(events...)
		}
		var matching []Event
		for _, event := range events {
			if _, ok := f[event.Type]; ok {
				matching = append(matching, event)
			}
		}
		return len(matching) == 0 || send(matching...)
	}
}
