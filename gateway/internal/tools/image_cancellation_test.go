package tools

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func TestCanceledInspectionDoesNotPublishOrPersistImage(t *testing.T) {
	s := builtinsForTest(t, "Read", "ReadImage")
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	inv := Invocation{CWD: t.TempDir(), Vision: true}
	inv.Images = ImageCodec{FormatSize: media.FormatSize, Envelope: media.ImageEnvelope}
	inv.Images.Inspect = func(data []byte) ImageHeader {
		mime := media.SniffImageMIME(data)
		width, height, ok := media.ImageDimensions(data, mime)
		if ok {
			cancel()
		}
		return ImageHeader{ID: media.ID(data), MIME: mime, Width: width, Height: height}
	}
	inv.Media = mediaFunc(func(context.Context, string, []byte) error {
		t.Fatal("unexpected image persistence")
		return nil
	})
	path := filepath.Join(inv.CWD, "preview.png")
	const args = `{"path":"preview.png"}`
	if err := os.WriteFile(path, []byte("unfinished\x00"), 0o600); err != nil {
		t.Fatal(err)
	}
	if r := execute(t, s, inv, "Read", args); r.Success || !strings.Contains(r.Content, "Binary file (image/png) — use ReadImage") {
		t.Fatalf("image hint: %+v", r)
	}
	if r := execute(t, s, inv, "ReadImage", args); r.Success || len(r.Media) != 0 || !strings.Contains(r.Content, "not a supported image") {
		t.Fatalf("bad signature: %+v", r)
	}
	const header = "\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x03\x00\x00\x00\x05"
	if err := os.WriteFile(path, []byte(header), 0o600); err != nil {
		t.Fatal(err)
	}
	r, err := s.Execute(ctx, inv, Call{Name: "ReadImage", Arguments: json.RawMessage(args)})
	if !errors.Is(err, context.Canceled) || r.Success || len(r.Media) != 0 || r.Content != "" {
		t.Fatalf("canceled image: %+v, %v", r, err)
	}
}
