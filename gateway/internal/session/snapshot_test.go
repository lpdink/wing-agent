package session

import (
	"context"
	"encoding/json"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestManualCompactAndRewindSnapshot(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{
		Config: coverageCompactionConfig(t),
		Summarize: func(context.Context, CompactRequest) (Summary, error) {
			return Summary{Text: "<summary>retained earlier context</summary>", Usage: conversation.Usage{PromptTokens: 28, CompletionTokens: 4}}, nil
		},
	})
	const id = "compacted-rewind"
	seedHistory(t, root, id, `{"session_name":"rewind history"}`,
		`{"uuid":"u1","role":"user","content":"first request"}`,
		`{"uuid":"a1","parent_uuid":"u1","role":"assistant","content_blocks":[{"type":"text","text":"first response"}]}`,
		`{"uuid":"u2","parent_uuid":"a1","role":"user","content":"draft request"}`,
	)
	_, events := coverageSubscription(t, ctx, service, id, "listener")
	if result, err := service.Compact(ctx, id, ""); err != nil || result != (CompactResult{"28", "4"}) {
		t.Fatalf("compact receipt: %+v, %v", result, err)
	}
	nextEvent(t, ctx, events, "compact_done")
	compactedStats := nextEvent(t, ctx, events, "context_stats")
	compacted, err := service.Get(ctx, id)
	if err != nil || len(compacted.Messages) != 1 || compacted.Messages[0].Sender != conversation.SenderCompaction {
		t.Fatalf("compacted window: %+v, %v", compacted.Messages, err)
	}
	if wire := compactedStats.Wire(); string(wire["message_count"]) != "1" || string(wire["context_window_tokens"]) != "96" || string(wire["system_prompt_parts"]) != "[]" {
		t.Fatalf("compacted context stats: %s", wire)
	}
	wantStats := compactedStats
	wantStats.Data = compacted
	if got, want := compactedStats.Wire(), wantStats.Wire(); !reflect.DeepEqual(got, want) {
		t.Fatalf("compaction stats differ from snapshot projection: got %s, want %s", got, want)
	}

	first := conversation.BranchTarget{UUID: "u1", Content: "first request", Role: conversation.RoleUser}
	current := conversation.BranchTarget{UUID: "current", Content: "(current)", Role: conversation.RoleUser}
	summary := compacted.Messages[0]
	for _, test := range []struct {
		target       string
		draft        *string
		messageCount int
		targets      []conversation.BranchTarget
	}{
		{"current", nil, 1, []conversation.BranchTarget{
			first,
			{UUID: "u2", Content: "draft request", Role: conversation.RoleUser},
			{UUID: summary.UUID, Content: summary.Text(), Role: conversation.RoleUser},
			current,
		}},
		{"u2", ptr("draft request"), 2, []conversation.BranchTarget{first, current}},
	} {
		if draft, err := service.Rewind(ctx, id, test.target); err != nil || !reflect.DeepEqual(draft, test.draft) {
			t.Fatalf("rewind %s draft: %v, %v", test.target, draft, err)
		}
		stats := nextEvent(t, ctx, events, "context_stats")
		syncEvent := nextEvent(t, ctx, events, "sync_session")
		branches := nextEvent(t, ctx, events, "branch_targets")
		after, err := service.Get(ctx, id)
		if err != nil || len(after.Messages) != test.messageCount {
			t.Fatalf("rewind %s window: %+v, %v", test.target, after.Messages, err)
		}
		wantStats := stats
		wantStats.Data = after
		if got, want := stats.Wire(), wantStats.Wire(); !reflect.DeepEqual(got, want) {
			t.Fatalf("rewind %s stats: got %s, want %s", test.target, got, want)
		}
		wantMessages, err := json.Marshal(after.Replay)
		if err != nil {
			t.Fatal(err)
		}
		wire := syncEvent.Wire()
		if wire["agent"] != nil || wire["name"] != nil || string(wire["messages"]) != string(wantMessages) ||
			!reflect.DeepEqual(Snapshot(syncEvent.Data.(rewindSyncSnapshot)).Draft, test.draft) {
			t.Fatalf("rewind %s sync: %s", test.target, wire)
		}
		var published []conversation.BranchTarget
		if err := json.Unmarshal(branches.Wire()["targets"], &published); err != nil || !reflect.DeepEqual(published, test.targets) {
			t.Fatalf("rewind %s published targets: got %+v, want %+v, err=%v", test.target, published, test.targets, err)
		}
		if got, err := service.Branches(ctx, id); err != nil || !reflect.DeepEqual(got, test.targets) {
			t.Fatalf("rewind %s listed targets: got %+v, want %+v, err=%v", test.target, got, test.targets, err)
		}
	}
	rewound, err := service.Resume(ctx, id, Override{})
	if err != nil || len(rewound.Replay) != 2 || rewound.Replay[0].Content != "first request" || rewound.Replay[1].Content != "first response" {
		t.Fatalf("resumed rewind replay: %+v, %v", rewound.Replay, err)
	}
}
