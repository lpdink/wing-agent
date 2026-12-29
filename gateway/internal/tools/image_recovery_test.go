package tools

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func TestReadPublishesImageRefOnlyAfterPersistence(t *testing.T) {
	s := builtinsForTest(t, "Read")
	inv := Invocation{CWD: t.TempDir(), Model: "图🌎: plain", ModelProviders: []ModelProvider{{Name: "local", VisionSibling: "camera"}}}
	const args = `{"path":"user's image.bin"}`
	path := filepath.Join(inv.CWD, "user's image.bin")
	data := []byte("GIF89a\x05\x00\x03\x00")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	failRead := func(reason string) {
		t.Helper()
		if r := execute(t, s, inv, "Read", args); r.Success || len(r.Media) != 0 || !strings.Contains(r.Content, reason) {
			t.Fatalf("want %q, got %+v", reason, r)
		}
	}
	denied := execute(t, s, inv, "Read", args)
	if denied.Success || !strings.Contains(denied.Content, `- name: "\u56fe\ud83c\udf0e: plain"`) || !strings.Contains(denied.Content, "'camera' in provider 'local'") {
		t.Fatalf("vision guidance: %+v", denied)
	}
	inv.Vision = true
	failRead("no image codec")
	inv.Images = ImageCodec{FormatSize: media.FormatSize, Envelope: media.ImageEnvelope, Inspect: func(b []byte) ImageHeader {
		mime := media.SniffImageMIME(b)
		w, h, _ := media.ImageDimensions(b, mime)
		return ImageHeader{MIME: mime, Width: w, Height: h, ID: media.ID(b), AppleCgBI: media.IsAppleCgBIPNG(b)}
	}}
	failRead("no media store")
	attempts := 0
	inv.Media = mediaFunc(func(_ context.Context, id string, b []byte) error {
		attempts++
		if id != media.ID(data) || !bytes.Equal(b, data) {
			t.Fatalf("unexpected persistence: %s %x", id, b)
		}
		if attempts == 1 {
			return os.ErrPermission
		}
		return nil
	})
	inv.ImageMaxBytes = int64(len(data) - 1)
	failRead(`user'"'"'s image.bin'`)
	inv.ImageMaxBytes = int64(len(data))
	if err := os.WriteFile(path, data[:9], 0o600); err != nil {
		t.Fatal(err)
	}
	failRead("cannot parse gif dimensions")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	failRead("failed to persist image bytes: Permission denied")
	r := execute(t, s, inv, "Read", args)
	if !r.Success || len(r.Media) != 1 || r.Media[0].ID != media.ID(data) || attempts != 2 || !strings.Contains(r.Content, "gif 5x3") {
		t.Fatalf("retry: %+v, attempts=%d", r, attempts)
	}

	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	inv.Media = mediaFunc(func(context.Context, string, []byte) error {
		cancel()
		return nil
	})
	r, err := s.Execute(ctx, inv, Call{Name: "Read", Arguments: []byte(args)})
	if !errors.Is(err, context.Canceled) || r.Success || len(r.Media) != 0 || r.Content != "" {
		t.Fatalf("canceled during persistence: %+v, %v", r, err)
	}
}

func TestReadChecksActualImageSizeOnTheOpenedFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "preview")
	data := []byte("GIF89a\x05\x00\x03\x00")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		t.Fatal(err)
	}
	prefix := make([]byte, len(data))
	if _, err := io.ReadFull(file, prefix); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(path, info.Size()+100); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	inv := Invocation{Vision: true, ImageMaxBytes: info.Size()}
	inv.Images = ImageCodec{FormatSize: media.FormatSize, Envelope: media.ImageEnvelope, Inspect: func([]byte) ImageHeader {
		t.Fatal("over-limit image reached inspection")
		return ImageHeader{}
	}}
	out, err := attachImage(t.Context(), inv, file, info, prefix)
	if err == nil || !strings.Contains(err.Error(), "per-image limit") || len(out.Media) != 0 {
		t.Fatalf("image grew after stat: %+v, %v", out, err)
	}
	if pos, err := file.Seek(0, io.SeekCurrent); err != nil || pos != inv.ImageMaxBytes+1 {
		t.Fatalf("unbounded image read at %d: %v", pos, err)
	}
}
