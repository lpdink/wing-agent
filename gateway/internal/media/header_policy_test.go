package media_test

import (
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func TestJPEGDimensionsMustComeFromACompleteFrameBeforeScanData(t *testing.T) {
	const soi = "\xff\xd8"
	const frame = "\xff\xc0\x00\x0b\x08\x00\x03\x00\x07\x01\x01\x11\x00"
	for _, prefix := range []string{
		"\xff\xda\x00\x02",                 // start of scan
		"\xff\xc0\x00\x06\x08\x00\x01\x00", // incomplete dimensions in a short frame
		"\xff\xe1\x00\x02bad",              // broken marker boundary
	} {
		data := []byte(soi + prefix + frame)
		ref, err := media.UploadImageRef(data, int64(len(data)), "bad.jpg")
		if ref.ID != "" || err == nil || !strings.Contains(err.Error(), "cannot read jpeg image dimensions") {
			t.Errorf("prefix=%x: ref=%+v err=%v", prefix, ref, err)
		}
	}
	data := []byte(soi + "\xff\xff\x01" + frame) // fill byte and standalone TEM marker
	ref, err := media.UploadImageRef(data, int64(len(data)), "ok.jpg")
	if err != nil || ref.Width != 7 || ref.Height != 3 || ref.ID != media.ID(data) {
		t.Fatalf("valid frame: %+v %v", ref, err)
	}
}

func TestEvictionAdviceTracksTheSourceOfEachOccurrence(t *testing.T) {
	ref := conversation.MediaRef{ID: "shared", Bytes: 4}
	messages := []conversation.Message{
		{Role: conversation.RoleUser, Media: []conversation.MediaRef{ref}},
		{Role: conversation.RoleTool, Media: []conversation.MediaRef{ref}},
	}
	// Each occurrence encodes to eight bytes. A single byte over budget evicts one whole quantum.
	policy := media.Policy{RequestBudgetBytes: 15, EvictQuantumBytes: 32}
	plan := media.Plan(messages, policy, true, nil)
	if len(plan) != 2 || plan[0].DropReason != media.Budget || plan[1].DropReason != media.Budget {
		t.Fatalf("rounded eviction: %+v", plan)
	}
	for i, want := range []string{"still in the session", "re-read the file"} {
		item := plan[i]
		if text := media.Placeholder(item.DropReason, messages[item.MessageIndex].Role, ""); !strings.Contains(text, want) {
			t.Errorf("occurrence %d: %s", i, text)
		}
	}
	policy.RequestBudgetBytes = 16
	plan = media.Plan(messages, policy, true, nil)
	if len(plan) != 2 {
		t.Fatalf("lost occurrences: %+v", plan)
	}
	for _, item := range plan {
		if item.DropReason != "" || media.Placeholder(item.DropReason, messages[item.MessageIndex].Role, "") != "" {
			t.Errorf("unexpected omission at exact budget: %+v", item)
		}
	}
}
