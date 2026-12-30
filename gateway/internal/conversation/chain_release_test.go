package conversation

import (
	"fmt"
	"runtime"
	"strings"
	"testing"
)

func compactedBodyLimit(chain *Chain) int {
	total := 0
	check := func(node Node) {
		if node.Message == nil {
			return
		}
		if node.Message.Content != nil {
			total += len(*node.Message.Content)
		}
		for _, block := range node.Message.Blocks {
			total += len(block.Text) + len(block.Thinking)
		}
	}
	for _, node := range chain.active {
		check(node)
	}
	for _, node := range chain.indexed {
		check(node)
	}
	return total
}

func TestHotCompactionReleasesOldBodies(t *testing.T) {
	for _, mode := range []string{"manual", "pending"} {
		t.Run(mode, func(t *testing.T) {
			runtime.GC()
			var before runtime.MemStats
			runtime.ReadMemStats(&before)
			chain := NewChain(nil)
			for round := range 20 {
				body := fmt.Sprintf("body-%02d-", round) + strings.Repeat("x", 1<<20)
				bodyUUID := fmt.Sprintf("body-%02d", round)
				appendPlan, err := chain.PlanAppend([]Node{{Message: &Message{UUID: bodyUUID, Role: RoleUser, Content: &body}}}, fixtureIDs("append"), fixtureTimestamp)
				if err != nil {
					t.Fatal(err)
				}
				chain, err = chain.Install(appendPlan)
				if err != nil {
					t.Fatal(err)
				}
				wantActive := 1
				if round > 0 {
					wantActive = 2
				}
				if len(chain.Active()) != wantActive {
					t.Fatalf("round %d active before compact = %d, want %d", round, len(chain.Active()), wantActive)
				}
				root := chain.Active()[0].Message.UUID
				summary := fmt.Sprintf("[Compact] short %02d", round)
				var plan HistoryPlan
				if mode == "manual" {
					plan, err = chain.PlanManualCommit(chain.PlanManualCompact(), summary, fmt.Sprintf("summary-%02d", round), fixtureTimestamp)
				} else {
					pending := PendingCompact{
						StartUUID: root, EndUUID: bodyUUID, CompactContent: summary,
						Timestamp: fmt.Sprintf("2026-01-01T12:00:%02d", round),
					}
					plan, err = chain.PlanPendingCompact(pending, nil, fixtureIDs("tail"), fixtureTimestamp)
				}
				if err != nil {
					t.Fatalf("round %d plan: %v", round, err)
				}
				chain, err = chain.Install(plan)
				if err != nil {
					t.Fatalf("round %d apply: %v", round, err)
				}
				if len(chain.Active()) != 1 || len(chain.indexed) != 1 || len(chain.shadowed) != 0 {
					t.Fatalf("round %d retained active=%d indexed=%d shadowed=%d", round, len(chain.Active()), len(chain.indexed), len(chain.shadowed))
				}
				if _, ok := chain.Find(bodyUUID); ok {
					t.Fatalf("round %d still indexes old body node", round)
				}
				if got := compactedBodyLimit(chain); got > 8<<10 {
					t.Fatalf("round %d retained %d body bytes", round, got)
				}
				if strings.Contains(chain.Window()[0].Text(), "body-") {
					t.Fatalf("round %d window kept old body text", round)
				}
				body = ""
			}
			runtime.GC()
			var after runtime.MemStats
			runtime.ReadMemStats(&after)
			if after.HeapAlloc > before.HeapAlloc+(12<<20) {
				t.Fatalf("live heap grew from %d to %d after 20 MiB of compacted bodies", before.HeapAlloc, after.HeapAlloc)
			}
		})
	}
}
