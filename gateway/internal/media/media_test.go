package media_test

import (
	"encoding/hex"
	"math"
	"reflect"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func TestImageHeaderFormats(t *testing.T) {
	for _, test := range []struct {
		name, header, mime string
		width, height      int64
	}{
		{"PNG", "89504e470d0a1a0a0000000d49484452000001900000012c", "image/png", 400, 300},
		{"GIF", "47494638396190012c01", "image/gif", 400, 300},
		{"JPEG", "ffd8ffe00004aaaaffffc2000708012c0190", "image/jpeg", 400, 300},
		{"WebP extended", "524946460000000057454250565038580a000000000000008f01002b0100", "image/webp", 400, 300},
		{"WebP lossless", "5249464600000000574542505650384c050000002f8fc14a00", "image/webp", 400, 300},
		{"WebP lossy", "524946460000000057454250565038200a0000000000009d012a90012c01", "image/webp", 400, 300},
	} {
		t.Run(test.name, func(t *testing.T) {
			data, err := hex.DecodeString(test.header)
			if err != nil {
				t.Fatal(err)
			}
			ref, err := media.UploadImageRef(data, int64(len(data)), "picture")
			if err != nil || ref.ID != media.ID(data) || len(ref.ID) != 64 || ref.MIME != test.mime || ref.Width != test.width || ref.Height != test.height || ref.Bytes != int64(len(data)) || ref.Name == nil || *ref.Name != "picture" || media.EstimateImageTokens(ref) != 160 {
				t.Fatalf("ref %+v err=%v", ref, err)
			}
			if _, _, ok := media.ImageDimensions(data[:len(data)-1], test.mime); ok {
				t.Fatal("accepted a truncated dimension header")
			}
		})
	}
}

func TestUploadValidationAndImageEnvelope(t *testing.T) {
	valid, _ := hex.DecodeString("89504e470d0a1a0a0000000d49484452ffffffffffffffff")
	cgbi, _ := hex.DecodeString("89504e470d0a1a0a0000000043674249")
	for _, test := range []struct {
		data  []byte
		limit int64
		name  string
		want  string
	}{
		{nil, 0, "", "empty request body"},
		{[]byte("unknown"), 3, "", "7 bytes exceeds the 3 bytes"},
		{valid, 100, strings.Repeat("图", 256), "256 characters exceeds"},
		{[]byte("garbage"), 100, "x.png", "gif/jpeg/png/webp expected"},
		{valid[:19], 100, "", "header truncated or corrupt"},
		{cgbi, 100, "", "Apple CgBI PNG variant"},
		{valid, 100, "", "4294967295x4294967295 exceeds the 8000 px long-edge limit"},
	} {
		if _, err := media.UploadImageRef(test.data, test.limit, test.name); err == nil || !strings.Contains(err.Error(), test.want) {
			t.Errorf("wanted %q, got %v", test.want, err)
		}
	}
	ref, err := media.UploadImageRefWithLimits(valid, 100, math.MaxUint32, "")
	if err != nil || ref.Name != nil || media.EstimateImageTokens(ref) != 24595658753492823 || ref.Width != math.MaxUint32 || ref.Height != math.MaxUint32 {
		t.Fatalf("large image ref %+v estimate=%d err=%v", ref, media.EstimateImageTokens(ref), err)
	}
	if actual := media.ImageEnvelope("/tmp/test.png", ref, 44); !strings.Contains(actual, "| png 4294967295x4294967295 | 24 bytes | id "+ref.ID[:8]+" | mtime 44]") {
		t.Fatalf("envelope %s", actual)
	}
	if media.FormatSize(1<<20-1) != "1.0 MB" || media.FormatSize(1024) != "1.0 KB" {
		t.Error("unexpected size labels")
	}
}

func TestPlanThresholdsAndOverflow(t *testing.T) {
	ref := func(id string, size int64) conversation.MediaRef { return conversation.MediaRef{ID: id, Bytes: size} }
	messages := []conversation.Message{
		{Role: conversation.RoleSystem, Media: []conversation.MediaRef{ref("ignore", 100)}},
		{Role: conversation.RoleUser, Media: []conversation.MediaRef{ref("big", 6), ref("repeat", 3)}},
		{Role: conversation.RoleTool, Media: []conversation.MediaRef{ref("repeat", 3), ref("new", 3)}},
	}
	limit := int64(3)
	for _, test := range []struct {
		name   string
		vision bool
		policy media.Policy
		want   []media.DropReason
	}{
		{"exact", true, media.Policy{RequestBudgetBytes: 12, EvictQuantumBytes: 4}, []media.DropReason{media.TooLarge, "", "", ""}},
		{"byte quantum", true, media.Policy{RequestBudgetBytes: 11, EvictQuantumBytes: 8}, []media.DropReason{media.TooLarge, media.Budget, media.Budget, ""}},
		{"count wins", true, media.Policy{MaxImages: 2, CountQuantum: 3, RequestBudgetBytes: 11, EvictQuantumBytes: 4}, []media.DropReason{media.TooLarge, media.Budget, media.Budget, media.Budget}},
		{"budget wins", true, media.Policy{MaxImages: 2, CountQuantum: 1, RequestBudgetBytes: 11, EvictQuantumBytes: 8}, []media.DropReason{media.TooLarge, media.Budget, media.Budget, ""}},
		{"text only", false, media.DefaultPolicy(), []media.DropReason{media.NoVision, media.NoVision, media.NoVision, media.NoVision}},
	} {
		t.Run(test.name, func(t *testing.T) {
			plan := media.Plan(messages, test.policy, test.vision, &limit)
			var reasons []media.DropReason
			var indices []int
			for _, occurrence := range plan {
				reasons = append(reasons, occurrence.DropReason)
				indices = append(indices, occurrence.MessageIndex)
			}
			if !reflect.DeepEqual(reasons, test.want) || !reflect.DeepEqual(indices, []int{1, 1, 2, 2}) {
				t.Fatalf("plan %+v", plan)
			}
		})
	}
	plan := media.Plan([]conversation.Message{{Role: conversation.RoleUser, Media: []conversation.MediaRef{ref("one", math.MaxInt64), ref("two", 1)}}}, media.Policy{RequestBudgetBytes: math.MaxInt64, EvictQuantumBytes: 1}, true, nil)
	if len(plan) != 2 || plan[0].DropReason != media.Budget || plan[1].DropReason != "" {
		t.Fatalf("overflow plan %+v", plan)
	}
}

func TestHistoricalImageTokenBoundaries(t *testing.T) {
	for _, test := range []struct{ w, h, want int64 }{
		{-1, 1024, 0}, {1024, 0, 0}, {1, 751, 2},
		{1 << 36, 1 << 36, 6296488643826193619},
		{1 << 40, 1 << 40, math.MaxInt64}, {math.MaxInt64, 1024, math.MaxInt64},
	} {
		got := media.EstimateImageTokens(conversation.MediaRef{Width: test.w, Height: test.h})
		if got != test.want {
			t.Errorf("%d x %d got %d want %d", test.w, test.h, got, test.want)
		}
	}
}
