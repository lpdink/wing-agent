package conversation

import (
	"strconv"
	"strings"
	"testing"
)

func benchmarkHistory(b *testing.B, eventEvery int, anchored, boundary bool) *Chain {
	b.Helper()
	userText := strings.Repeat("Review the incident timeline and identify gaps. ", 8)
	assistantText := strings.Repeat("The next step is to check the source records. ", 16)
	usage := &Usage{PromptTokens: 60_000}
	nodes := make([]Node, 10_000)
	parent, messages := "", 0
	for i := range nodes {
		id := "history-" + strconv.Itoa(i)
		if eventEvery > 0 && i%eventEvery != 0 {
			nodes[i] = Node{Event: &Event{UUID: id, ParentUUID: parent, Type: "done"}}
		} else {
			message := &Message{UUID: id, ParentUUID: parent, Role: RoleUser, Content: &userText}
			if messages%2 == 1 {
				message.Role, message.Content = RoleAssistant, nil
				message.Blocks = []Block{{Type: BlockText, Text: assistantText}}
				if anchored {
					message.Usage = usage
				}
			}
			nodes[i] = Node{Message: message}
			messages++
		}
		parent = id
	}
	if boundary {
		nodes[0].Message.UsageBoundaryUUID = "history-2499"
	}
	return NewChain(nodes)
}

func BenchmarkContextStats(b *testing.B) {
	for _, workload := range []struct {
		name               string
		eventEvery         int
		anchored, boundary bool
	}{
		{name: "anchored", anchored: true},
		{name: "estimated"},
		{name: "event_dense", eventEvery: 5, anchored: true},
		{name: "event_dense_boundary", eventEvery: 5, anchored: true, boundary: true},
	} {
		b.Run(workload.name, func(b *testing.B) {
			chain := benchmarkHistory(b, workload.eventEvery, workload.anchored, workload.boundary)
			for b.Loop() {
				chain.ContextStats()
			}
		})
	}
}

func BenchmarkHistorySnapshot(b *testing.B) {
	for _, state := range []string{"compacted", "rewound"} {
		b.Run(state, func(b *testing.B) {
			chain := benchmarkHistory(b, 0, true, false)
			pending := PendingCompact{StartUUID: "history-0", EndUUID: "history-4999", CompactContent: "[Compact] earlier history"}
			plan, err := chain.PlanPendingCompact(pending, nil, fixtureIDs("retained"), fixtureTimestamp)
			if err != nil {
				b.Fatal(err)
			}
			chain, err = chain.Install(plan)
			if err != nil {
				b.Fatal(err)
			}
			if state == "rewound" {
				rewind, err := chain.PlanRewind("retained-2500", "rewind", fixtureTimestamp)
				if err != nil {
					b.Fatal(err)
				}
				chain, err = chain.Install(rewind.HistoryPlan)
				if err != nil {
					b.Fatal(err)
				}
			}
			for b.Loop() {
				chain.Window()
				chain.ContextStats()
			}
		})
	}
}

func BenchmarkDecideCompaction(b *testing.B) {
	input := "Check whether the deployment reached every region."
	next := &Message{Role: RoleUser, Content: &input}
	limits := &CompactLimits{WindowTokens: 80_000, KeepRecentTokens: 10_000}
	for _, workload := range []struct {
		name    string
		limits  *CompactLimits
		pending *PendingCompact
		next    *Message
	}{
		{name: "input", limits: limits, next: next},
		{name: "below_trigger", limits: limits},
		{name: "pending_input", limits: limits, next: next, pending: &PendingCompact{StartUUID: "history-0", EndUUID: "history-7499"}},
		{name: "start", limits: &CompactLimits{WindowTokens: 65_000, KeepRecentTokens: 10_000}},
	} {
		b.Run(workload.name, func(b *testing.B) {
			chain := benchmarkHistory(b, 0, true, false)
			for b.Loop() {
				chain.DecideCompaction(workload.limits, workload.pending, false, workload.next)
			}
		})
	}
}
