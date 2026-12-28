package session

import (
	"bytes"
	"errors"
	"image"
	"image/png"
	"os"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestForkCopiesOnlyMediaInConfirmedPrefix(t *testing.T) {
	ctx := testContext(t)
	service, _, _ := fileService(t, ctx, Options{})
	workspace := t.TempDir()
	parent, err := service.Create(ctx, CreateOptions{Workspace: &workspace})
	if err != nil {
		t.Fatal(err)
	}
	id := parent.ID
	events := serviceWatcher(t, ctx, service, id, "watch")
	upload := func(width int) (conversation.MediaRef, []byte) {
		t.Helper()
		var buf bytes.Buffer
		if err := png.Encode(&buf, image.NewGray(image.Rect(0, 0, width, 1))); err != nil {
			t.Fatal(err)
		}
		ref, err := service.UploadMedia(ctx, id, "sample.png", buf.Bytes())
		if err != nil || ref.Width != int64(width) || ref.MIME != "image/png" {
			t.Fatalf("upload: %+v, %v", ref, err)
		}
		return ref, buf.Bytes()
	}
	first, data := upload(1)
	second, _ := upload(2)
	path, err := parent.Execution.Media.Path(ctx, first.ID)
	if err != nil || path == "" {
		t.Fatalf("media path: %q, %v", path, err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	input := Input{RequestID: "picture", Content: "keep", Media: []conversation.MediaRef{first}}
	if err := service.Post(ctx, id, input); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("missing media: %v", err)
	}
	if err := parent.Execution.Media.WriteMedia(ctx, first.ID, data); err != nil {
		t.Fatal(err)
	}
	if err := service.Post(ctx, id, input); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "delivered")
	nextEvent(t, ctx, events, "user_message_queued")
	commit := nextEvent(t, ctx, events, "user_message_committed").Data.(InputCommit)
	if len(commit.Message.Media) != 1 || commit.Message.Media[0].ID != first.ID {
		t.Fatalf("media commit: %+v", commit)
	}
	coverageEvent(t, ctx, events, "done", "error", "user_message_committed")
	if err := service.Post(ctx, id, Input{RequestID: "later", Content: "omit", Media: []conversation.MediaRef{second}}); err != nil {
		t.Fatal(err)
	}
	cut := awaitEvent(t, ctx, events, "user_message_committed").Data.(InputCommit).Message.UUID
	awaitEvent(t, ctx, events, "done")
	fork, err := service.Fork(ctx, id, cut)
	if err != nil || fork.Draft != "omit" || len(fork.Session.Messages) != 1 ||
		fork.Session.Messages[0].UUID == commit.Message.UUID {
		t.Fatalf("forked prefix: %+v, %v", fork, err)
	}
	child := fork.Session.ID
	if got, err := service.ReadMedia(ctx, child, second.ID); err != nil || len(got) != 0 {
		t.Fatalf("omitted media copied: %d bytes, %v", len(got), err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if r, err := service.Release(ctx, child); err != nil || !r.Released {
		t.Fatalf("release: %+v, %v", r, err)
	}
	if cwd, err := service.ReadWorkspace(ctx, child); err != nil || value(cwd) != workspace {
		t.Fatalf("cold fork workspace: %v, %v", cwd, err)
	}
	cold, err := service.Resume(ctx, child, Override{})
	if err != nil || len(cold.Messages) != 1 || len(cold.Messages[0].Media) != 1 || cold.Messages[0].Media[0].ID != first.ID {
		t.Fatalf("cold media: %+v, %v", cold.Messages, err)
	}
	if got, err := cold.Execution.Media.Read(ctx, first.ID); err != nil || !bytes.Equal(got, data) {
		t.Fatalf("child depended on source: %d bytes, %v", len(got), err)
	}
}
