package conversation

import (
	"fmt"
	"reflect"
	"testing"
)

func assertContextStats(t *testing.T, chain *Chain, want ContextStats) {
	t.Helper()
	got := chain.ContextStats()
	if !reflect.DeepEqual(got, want) {
		t.Errorf("stats=%+v (anchor=%v, dangling=%v), want %+v (anchor=%v, dangling=%v)",
			got, got.Anchor, boundaryValue(got.DanglingBoundary), want, want.Anchor, boundaryValue(want.DanglingBoundary))
	}
}

func boundaryValue(boundary *string) string {
	if boundary == nil {
		return "absent"
	}
	return fmt.Sprintf("%q", *boundary)
}

func estimatedWindowTokens(window []Message) int64 {
	var tokens int64
	for _, message := range window {
		tokens += EstimateMessageTokens(message)
	}
	return tokens
}

func TestContextStatsBoundaryOrder(t *testing.T) {
	for _, test := range []struct {
		name, first, last string
		anchor            bool
		dangling          *string
	}{
		{name: "null leaves forward event boundary in effect", first: `"early-event"`, last: `null`, anchor: true},
		{name: "resolved declaration clears dangling", first: `"missing"`, last: `"early-event"`, anchor: true},
		{name: "furthest boundary wins", first: `"late-event"`, last: `"root"`},
		{name: "boundary excludes the anchor itself", first: `null`, last: `"a"`},
		{name: "only last dangling declaration is reported", first: `"missing-first"`, last: `"missing-last"`, dangling: new("missing-last")},
		{name: "explicit empty is dangling", first: `"early-event"`, last: `""`, dangling: new("")},
	} {
		t.Run(test.name, func(t *testing.T) {
			chain := NewChain([]Node{
				typedRow(t, fmt.Sprintf(`{"role":"user","uuid":"root","content":"start","usage_boundary_uuid":%s}`, test.first)),
				typedRow(t, `{"role":"assistant","uuid":"old","parent_uuid":"root","usage":{"prompt_tokens":200}}`),
				typedRow(t, `{"role":"event","type":"done","uuid":"early-event","parent_uuid":"old"}`),
				typedRow(t, `{"role":"assistant","uuid":"a","parent_uuid":"early-event","usage":{"prompt_tokens":81}}`),
				typedRow(t, fmt.Sprintf(`{"role":"user","uuid":"declaration","parent_uuid":"a","usage_boundary_uuid":%s}`, test.last)),
				typedRow(t, `{"role":"event","type":"done","uuid":"late-event","parent_uuid":"declaration"}`),
				typedRow(t, `{"role":"assistant","uuid":"zero","parent_uuid":"late-event","usage":{"prompt_tokens":0}}`),
			})
			want := ContextStats{MessageCount: 5, DanglingBoundary: test.dangling}
			if test.anchor {
				want.Tokens, want.Anchor = 81, &UsageAnchor{MessageIndex: 2, PromptTokens: 81}
			} else {
				want.Tokens = estimatedWindowTokens(chain.Window())
			}
			assertContextStats(t, chain, want)
		})
	}
}

func TestContextStatsAfterPendingCompactAndRewind(t *testing.T) {
	chain := NewChain([]Node{
		typedRow(t, `{"role":"user","uuid":"u","content":"start"}`),
		typedRow(t, `{"role":"event","type":"done","uuid":"e","parent_uuid":"u"}`),
		typedRow(t, `{"role":"assistant","uuid":"a","parent_uuid":"e","usage":{"prompt_tokens":200}}`),
	})
	assertContextStats(t, chain, ContextStats{MessageCount: 2, Tokens: 200, Anchor: &UsageAnchor{MessageIndex: 1, PromptTokens: 200}})
	pending := PendingCompact{StartUUID: "u", EndUUID: "u", CompactContent: "[Compact] start"}
	next := Message{Role: RoleUser, Content: new("continue")}
	plan, err := chain.PlanPendingCompact(pending, &next, fixtureIDs("compact"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	chain, err = chain.Install(plan)
	if err != nil {
		t.Fatal(err)
	}
	assertContextStats(t, chain, ContextStats{MessageCount: 3, Tokens: estimatedWindowTokens(chain.Window())})

	rewind, err := chain.PlanRewind(plan.Tip(), "rewind", fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	chain, err = chain.Install(rewind.HistoryPlan)
	if err != nil {
		t.Fatal(err)
	}
	assertContextStats(t, chain, ContextStats{MessageCount: 2, Tokens: estimatedWindowTokens(chain.Window())})
}
