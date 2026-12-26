// Package cacheledger records and reports a session's provider cache observations.
package cacheledger

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"log/slog"
	"math"
	"slices"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const (
	MaxCalls     = 200
	DefaultLimit = 20

	cold          = "cold"
	coldExpired   = "cold_expired"
	prefixBroken  = "prefix_broken"
	hit           = "hit"
	granular      = "block_granularity"
	underdelivery = "provider_underdelivered"
)

// Call describes the exact ordered segments and usage observed for a request.
type Call struct {
	SessionID string
	Purpose   string
	Model     string
	Provider  string
	Prompt    int64
	Cached    int64
	Segments  []cache.Segment
}

// Attribution is returned only after SQLite confirms the ledger transaction.
// The zero value denotes unavailable attribution.
type Attribution struct {
	Expected *int64
	Verdict  string
	Diverged string
}

// Ledger shares the gateway's database and keeps no in-memory session state.
type Ledger struct {
	db  *sqlite.DB
	log *slog.Logger
}

func New(db *sqlite.DB, logger *slog.Logger) *Ledger {
	return &Ledger{db: db, log: logger}
}

func (l *Ledger) Record(ctx context.Context, call Call) Attribution {
	return l.recordAt(ctx, call, time.Now().Local())
}

func (l *Ledger) recordAt(ctx context.Context, call Call, now time.Time) Attribution {
	if l.db == nil || len(call.Segments) == 0 || ctx.Err() != nil {
		return Attribution{}
	}
	ctx, cancel := context.WithTimeout(ctx, sqlite.DiagnosticBusyTimeout)
	defer cancel()
	prefixes := prefixFingerprints{segments: call.Segments, hashes: make(map[int]string)}
	fp, err := prefixes.at(ctx, len(call.Segments))
	if err != nil {
		return Attribution{}
	}
	leaf := strings.HasPrefix(call.Purpose, "aside:")
	var blob []byte
	if !leaf {
		blob, err = encodeHead(ctx, call.Segments)
		if err != nil {
			l.warn(ctx, "encode cache snapshot", call.SessionID, err)
			return Attribution{}
		}
	}
	var result Attribution
	err = l.db.WithTx(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		head, err := headFingerprint(ctx, q, call.SessionID)
		if err != nil || (leaf && head == "") {
			return err
		}
		calls, err := recent(ctx, q, call.SessionID)
		if err != nil {
			return err
		}
		ref, err := findReference(ctx, calls, prefixes)
		if err != nil {
			return err
		}
		latest := chainTip(calls, head)
		fork, ref, err := l.findFork(ctx, q, call.SessionID, prefixes, latest, ref, leaf)
		if err != nil {
			return err
		}
		verdict, expected := decide(ref, fork != nil, call.Cached, latest != nil, now)
		result = Attribution{Expected: expected, Verdict: verdict}
		if fork != nil {
			result.Diverged = fork.Label
		}
		entry := record{
			CallRow: CallRow{TS: now.Format("2006-01-02T15:04:05.000"), Model: call.Model, Purpose: call.Purpose,
				Prompt: call.Prompt, Cached: call.Cached, Expected: expected, Verdict: verdict, Fingerprint: fp},
			Segments: len(call.Segments), TSMillis: new(now.UnixMilli()), Fork: fork,
		}
		if ref != nil {
			entry.RefFingerprint = &ref.Fingerprint
		}
		if err := insertCall(ctx, q, call.SessionID, call.Provider, entry); err != nil {
			return err
		}
		if !leaf {
			if err := saveHead(ctx, q, call.SessionID, fp, blob); err != nil {
				return err
			}
		}
		return trimCalls(ctx, q, call.SessionID)
	})
	if err != nil {
		l.warn(ctx, "record cache call", call.SessionID, err)
		return Attribution{}
	}
	return result
}

func chainTip(calls []record, head string) *record {
	if len(calls) == 0 {
		return nil
	}
	if head == "" {
		return &calls[0]
	}
	index := slices.IndexFunc(calls, func(call record) bool {
		return call.Fingerprint == head && !strings.HasPrefix(call.Purpose, "aside:")
	})
	if index == -1 {
		return nil
	}
	return &calls[index]
}

func (l *Ledger) warn(ctx context.Context, message, id string, err error) {
	if l.log != nil {
		l.log.WarnContext(ctx, message, "session_id", id, "error", err)
	}
}

type prefixFingerprints struct {
	segments []cache.Segment
	hashes   map[int]string
}

func (p prefixFingerprints) at(ctx context.Context, length int) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if fp, ok := p.hashes[length]; ok {
		return fp, nil
	}
	fp, err := hashSegments(ctx, p.segments[:length])
	if err != nil {
		return "", err
	}
	p.hashes[length] = fp
	return fp, nil
}

// Consume the same label:sha stream as cache.Fingerprint in bounded writes.
// Candidates and persisted heads can be large while SQLite is leased.
func hashSegments(ctx context.Context, segments []cache.Segment) (string, error) {
	digest := sha256.New()
	for i, segment := range segments {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		if i != 0 {
			_, _ = digest.Write([]byte{'|'})
		}
		for _, part := range [...]string{segment.Label, ":", segment.SHA} {
			for len(part) > 0 {
				if err := ctx.Err(); err != nil {
					return "", err
				}
				n := min(len(part), snapshotChunkSize)
				_, _ = digest.Write([]byte(part[:n]))
				part = part[n:]
			}
		}
	}
	return hex.EncodeToString(digest.Sum(nil)[:8]), ctx.Err()
}

func findReference(ctx context.Context, calls []record, prefixes prefixFingerprints) (*record, error) {
	for i, call := range calls {
		if call.Prompt <= 0 || call.Segments < 0 || call.Segments > len(prefixes.segments) {
			continue
		}
		fp, err := prefixes.at(ctx, call.Segments)
		if err != nil {
			return nil, err
		}
		if call.Fingerprint == fp {
			return &calls[i], nil
		}
	}
	return nil, ctx.Err()
}

func decide(ref *record, hasFork bool, cached int64, hasHistory bool, now time.Time) (string, *int64) {
	if ref == nil {
		if hasHistory || hasFork {
			return prefixBroken, nil
		}
		return cold, nil
	}
	if ref.TSMillis != nil && now.Sub(time.UnixMilli(*ref.TSMillis)) > 72*time.Hour {
		return coldExpired, nil
	}
	if hasFork {
		return prefixBroken, nil
	}
	tolerance := max(256, int64(math.Ceil(0.02*float64(ref.Prompt))))
	switch {
	case cached >= ref.Prompt:
		return hit, &ref.Prompt
	case cached >= ref.Prompt-tolerance:
		return granular, &ref.Prompt
	default:
		return underdelivery, &ref.Prompt
	}
}
