package memory

import (
	"errors"
	"strings"
	"testing"
)

func TestDecodeSearchCannotSilentlyDropScopeOrReplaceInvalidUnicode(t *testing.T) {
	for _, test := range []struct{ input, why string }{
		{`{"sources":["trace"]}`, "text: Field required"},
		{`{"text":"fact","source":"trace"}`, "source: Extra inputs"},
		{`{"text":"fact","sources":["trace",null]}`, "sources: Input should be a valid string"},
		{`{"text":"fact","workspace":null}`, "workspace: Omit unused fields"},
		{`{"text":"fact","offset":1.5}`, "offset: Input should be a valid integer"},
		{`{"text":"\ud800"}`, "Invalid UTF-8"},
		{`{"text":"\ud800\u0041"}`, "Invalid UTF-8"},
		{`{"text":"\udfff"}`, "Invalid UTF-8"},
	} {
		err := DecodeInput([]byte(test.input), &Browse{}, "text")
		var problem *InputError
		if !errors.As(err, &problem) || !strings.Contains(err.Error(), test.why) {
			t.Errorf("%s: %v, want %s", test.input, err, test.why)
		}
	}
	var query Browse
	if err := DecodeInput([]byte(`{"text":"\ud83d\ude80 \u8bb0\u5fc6","sources":["explicit"],"offset":0}`), &query, "text"); err != nil {
		t.Fatal(err)
	}
	s := newTestStore(t)
	r, err := s.Create(t.Context(), "🚀 记忆", "saved", nil)
	must(t, r, err)
	if p := memoryPage(t, s, query); len(p.Items) != 1 || p.Items[0].ID != r.ID {
		t.Fatalf("unicode query: %+v", p)
	}
}

func TestDecodePaginationOverflowDoesNotRestartAtPageOne(t *testing.T) {
	for _, field := range []string{"limit", "offset"} {
		err := DecodeInput([]byte(`{"`+field+`":9223372036854775808}`), &Browse{})
		var problem *Error
		if !errors.As(err, &problem) || problem.Status != 400 || !strings.HasPrefix(err.Error(), field+" must be") {
			t.Errorf("%s overflow: %v", field, err)
		}
	}
}

func TestInvalidScopeAndEditsAreRejectedBeforeStorage(t *testing.T) {
	ctx, s := t.Context(), newTestStore(t)
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Browse(ctx, Browse{}); !errors.Is(err, errUnavailable) {
		t.Fatalf("closed store: %v", err)
	}
	rejected := func(err error, field string) {
		t.Helper()
		var problem *Error
		if !errors.As(err, &problem) || problem.Status != 400 || !strings.Contains(problem.Detail, field) {
			t.Errorf("expected input error for %s, got %v", field, err)
		}
	}
	_, err := s.Create(ctx, "fact", "body", &Origin{SessionID: "../foreign", ModelName: "model"})
	rejected(err, "session_id")
	origin := Origin{SessionID: "one", ModelName: " "}
	_, err = s.CreateDream(ctx, "fact", "body", origin, "u", stamp())
	rejected(err, "model_name")
	origin.ModelName = "model"
	_, err = s.CreateDream(ctx, "fact", "body", origin, "", stamp())
	rejected(err, "message_uuid")
	_, err = s.CreateDream(ctx, "fact", "body", origin, "u", "2026-06-01T12:00")
	rejected(err, "ISO")
	_, err = s.Update(ctx, 1, Patch{Summary: new(strings.Repeat("记", SummaryLimit+1)), Content: new("replacement")})
	rejected(err, "summary")
	_, err = s.Update(ctx, 1, Patch{Summary: new("replacement"), Content: new("bad\x00text")})
	rejected(err, "content")
	_, err = s.Browse(ctx, Browse{SessionID: new("bad/id")})
	rejected(err, "session_id")
	_, err = s.Browse(ctx, Browse{Workspace: new(" ")})
	rejected(err, "workspace")
	_, err = s.Browse(ctx, Browse{Since: new("2026-06-01T12:00")})
	rejected(err, "since")
	_, err = s.Browse(ctx, Browse{Text: new("忆")})
	rejected(err, "more specific")
}
