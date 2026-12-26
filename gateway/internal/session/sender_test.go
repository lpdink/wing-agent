package session

import (
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestMergedSenderAndOriginAreIndependent(t *testing.T) {
	first := Input{Content: "first", Sender: conversation.SenderAgent, OriginSessionID: "source"}
	second := Input{Content: "second", Sender: conversation.SenderWake, OriginSessionID: "source"}
	mixed := mergeInput([]Input{first, second})
	if mixed.Sender != conversation.SenderMixed || mixed.OriginSessionID != "source" || mixed.Text() != "first\nsecond" {
		t.Fatalf("mixed merged message: %+v", mixed)
	}
	second.Sender, second.OriginSessionID = conversation.SenderAgent, "another"
	merged := mergeInput([]Input{first, second})
	if merged.Sender != conversation.SenderAgent || merged.OriginSessionID != "" {
		t.Fatalf("agent merged message: %+v", merged)
	}
}
