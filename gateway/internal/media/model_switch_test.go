package media_test

import (
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func TestImageFallbackTracksModelAndStorageAvailability(t *testing.T) {
	messages := []conversation.Message{
		{Role: conversation.RoleUser, Media: []conversation.MediaRef{{ID: "paste", Bytes: 12}}},
		{Role: conversation.RoleTool, Media: []conversation.MediaRef{{ID: "preview", Bytes: 6}}},
	}
	limit := int64(6)
	plan := media.Plan(messages, media.DefaultPolicy(), false, &limit)
	if len(plan) != 2 || plan[0].DropReason != media.NoVision || plan[1].DropReason != media.NoVision {
		t.Fatalf("text-only model: %+v", plan)
	}
	const path = "images/paste.png"
	if text := media.Placeholder(plan[0].DropReason, conversation.RoleUser, path); !strings.Contains(text, "saved at "+path) {
		t.Fatalf("saved image: %q", text)
	}
	if text := media.Placeholder(plan[0].DropReason, conversation.RoleUser, ""); !strings.Contains(text, "kept in the session") {
		t.Fatalf("memory image: %q", text)
	}
	if text := media.Placeholder(plan[1].DropReason, conversation.RoleTool, ""); text != "(image omitted: this model does not accept image input)" {
		t.Fatalf("tool image: %q", text)
	}

	plan = media.Plan(messages, media.DefaultPolicy(), true, &limit)
	if len(plan) != 2 || plan[0].DropReason != media.TooLarge || plan[1].DropReason != "" {
		t.Fatalf("after switching to vision: %+v", plan)
	}
	if text := media.Placeholder(plan[0].DropReason, conversation.RoleUser, ""); !strings.Contains(text, "per-image size limit") {
		t.Fatalf("oversized image: %q", text)
	}
}
