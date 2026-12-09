package media

import (
	"math/big"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

// Policy controls the high-water marks and batched eviction of old images.
type Policy struct {
	MaxImages          int
	CountQuantum       int
	RequestBudgetBytes int64
	EvictQuantumBytes  int64
}

func DefaultPolicy() Policy {
	return Policy{MaxImages: -1, CountQuantum: 8, RequestBudgetBytes: 36 << 20, EvictQuantumBytes: 18 << 20}
}

type DropReason string

const (
	NoVision DropReason = "no_vision"
	TooLarge DropReason = "too_large"
	Budget   DropReason = "budget"
)

// Occurrence represents one image position, including repeated IDs.
type Occurrence struct {
	MessageIndex int
	Ref          conversation.MediaRef
	DropReason   DropReason
}

// Plan computes the oldest-first evictions without reading stored image bytes.
func Plan(messages []conversation.Message, policy Policy, vision bool, maxImageBytes *int64) []Occurrence {
	var occurrences []Occurrence
	var eligible []int
	for i, msg := range messages {
		if msg.Role == conversation.RoleSystem {
			continue
		}
		for _, ref := range msg.Media {
			occurrence := Occurrence{MessageIndex: i, Ref: ref}
			switch {
			case !vision:
				occurrence.DropReason = NoVision
			case maxImageBytes != nil && ref.Bytes > *maxImageBytes:
				occurrence.DropReason = TooLarge
			default:
				eligible = append(eligible, len(occurrences))
			}
			occurrences = append(occurrences, occurrence)
		}
	}
	if len(eligible) == 0 {
		return occurrences
	}
	drop := byteDrops(occurrences, eligible, policy)
	if policy.MaxImages > 0 && len(eligible) > policy.MaxImages {
		excess := len(eligible) - policy.MaxImages
		quantum := min(max(1, policy.CountQuantum), len(eligible))
		rounded := excess + min((quantum-excess%quantum)%quantum, len(eligible)-excess)
		drop = max(drop, rounded)
	}
	for _, index := range eligible[:drop] {
		occurrences[index].DropReason = Budget
	}
	return occurrences
}

func byteDrops(occurrences []Occurrence, eligible []int, policy Policy) int {
	// Stored references can declare large byte counts, including repeated IDs.
	// Sum and round exactly even when the request total exceeds an int64.
	var total, encoded big.Int
	length := func(index int) *big.Int {
		n := max(0, occurrences[index].Ref.Bytes)
		groups := n / 3
		if n%3 != 0 {
			groups++
		}
		encoded.SetInt64(groups)
		return encoded.Lsh(&encoded, 2)
	}
	for _, index := range eligible {
		total.Add(&total, length(index))
	}
	total.Sub(&total, big.NewInt(policy.RequestBudgetBytes))
	if total.Sign() <= 0 {
		return 0
	}
	quantum := big.NewInt(max(1, policy.EvictQuantumBytes))
	var remainder big.Int
	total.QuoRem(&total, quantum, &remainder)
	if remainder.Sign() != 0 {
		total.Add(&total, big.NewInt(1))
	}
	total.Mul(&total, quantum)
	for count, index := range eligible {
		total.Sub(&total, length(index))
		if total.Sign() <= 0 {
			return count + 1
		}
	}
	return len(eligible)
}

func Placeholder(reason DropReason, role conversation.Role, path string) string {
	switch reason {
	case NoVision:
		if role == conversation.RoleUser {
			if path != "" {
				return "(image omitted: this model does not accept image input; the image is saved at " + path + ")"
			}
			return "(image omitted: this model does not accept image input; the image is kept in the session)"
		}
		return "(image omitted: this model does not accept image input)"
	case Budget:
		if role == conversation.RoleUser {
			return "(image omitted from this request: context image budget; the image is still in the session)"
		}
		return "(image omitted from this request: context image budget; re-read the file to attach it again)"
	case TooLarge:
		return "(image omitted: exceeds this provider's per-image size limit)"
	default:
		return ""
	}
}
