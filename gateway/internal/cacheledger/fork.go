package cacheledger

import (
	"context"
	"math"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func (l *Ledger) findFork(ctx context.Context, q *sqlite.Queries, id string, prefixes prefixFingerprints, calls []record, ref *record) (*ForkRow, *record, error) {
	if len(calls) == 0 {
		return nil, ref, nil
	}
	latest := calls[0]
	// The normal append path can decide from the stored fingerprint alone.
	if latest.Segments >= 0 && latest.Segments <= len(prefixes.segments) &&
		(ref == nil || latest.Segments >= ref.Segments) && latest.Fingerprint == prefixes.at(latest.Segments) {
		return nil, ref, nil
	}
	blob, err := lookupHead(ctx, q, id, latest.Fingerprint)
	if err != nil {
		return nil, nil, err
	}
	prior, err := decodeHead(blob, latest.Fingerprint)
	if err != nil {
		// The upsert in this transaction replaces a missing or damaged head.
		l.warn(ctx, "cache snapshot unavailable", id, err)
		return nil, nil, nil
	}
	limit := len(prior)
	if ref != nil {
		limit = ref.Segments
	}
	fork := compareHead(prior, prefixes.segments, limit, latest.TS)
	if fork != nil && ref != nil {
		fork.TokensLost = new(estimateLostTokens(prefixes.segments, fork.Index, ref))
	}
	return fork, ref, nil
}

func compareHead(prior, current []cache.Segment, limit int, latestTS string) *ForkRow {
	index := 0
	for index < min(len(prior), len(current)) && sameKey(prior[index], current[index]) {
		index++
	}
	if index >= limit {
		return nil
	}
	fork := &ForkRow{Index: index, SegmentsAffected: len(prior) - index, Detail: ForkDetail{RefTS: &latestTS}}
	var old, next *cache.Segment
	if index < len(prior) {
		old = &prior[index]
		fork.Detail.SHABefore = &old.SHA
	}
	if index < len(current) {
		next = &current[index]
		fork.Detail.SHAAfter = &next.SHA
	}
	switch {
	case next == nil:
		fork.Kind, fork.Label = "remove", old.Label
	case old == nil || !hasLabel(prior[index:], next.Label):
		fork.Kind, fork.Label = "insert", next.Label
	case !hasLabel(current[index:], old.Label):
		fork.Kind, fork.Label = "remove", old.Label
	default:
		fork.Kind, fork.Label = "modify", next.Label
	}
	var source *cache.Source
	if next != nil && next.Label == fork.Label {
		source = next.Src
	}
	if source == nil && old != nil && old.Label == fork.Label {
		source = old.Src
	}
	if source != nil {
		fork.Detail.Path, fork.Detail.MTime, fork.Detail.Size = &source.Path, source.MTime, source.Size
	}
	return fork
}

func sameKey(left, right cache.Segment) bool {
	return left.Label == right.Label && left.SHA == right.SHA
}

func hasLabel(segments []cache.Segment, label string) bool {
	return slices.ContainsFunc(segments, func(segment cache.Segment) bool { return segment.Label == label })
}

func estimateLostTokens(segments []cache.Segment, forkIndex int, ref *record) int64 {
	var before, total int64
	for index, segment := range segments[:ref.Segments] {
		total += int64(segment.Chars)
		if index < forkIndex {
			before = total
		}
	}
	if total <= 0 {
		return 0
	}
	lost := math.RoundToEven(float64(ref.Prompt) * (1 - float64(before)/float64(total)))
	if lost >= float64(ref.Prompt) {
		return ref.Prompt
	}
	return int64(lost)
}

func blame(calls []record, position int, label string) (string, *bool) {
	call := calls[position]
	switch {
	case call.Verdict == underdelivery:
		return "provider", nil
	case call.Verdict == cold || call.Verdict == coldExpired:
		return "cold", nil
	case strings.HasPrefix(label, "rules:"), strings.HasPrefix(label, "skills:"):
		return "external", new(true)
	case strings.HasPrefix(label, "tools:"):
		return "tools", new(true)
	case strings.HasPrefix(label, "history:") && compactBetween(calls[position+1:], call.RefFingerprint):
		return "compact", new(false)
	default:
		return "composition", new(false)
	}
}

func compactBetween(earlier []record, ref *string) bool {
	if ref == nil || *ref == "" {
		return false
	}
	var compacted bool
	for _, call := range earlier {
		if call.Fingerprint == *ref {
			return compacted
		}
		compacted = compacted || call.Purpose == "compact"
	}
	return false
}
