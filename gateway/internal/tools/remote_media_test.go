package tools

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/media"
)

func remoteImageData(t *testing.T, images ...map[string]string) json.RawMessage {
	t.Helper()
	raw, err := json.Marshal(images)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func remoteGIF(data []byte) map[string]string {
	return map[string]string{"mime": "image/gif", "data": base64.StdEncoding.EncodeToString(data)}
}

func TestRemoteImageValidationBeforeWrites(t *testing.T) {
	source := []byte("GIF89a\x01\x00\x02\x00")
	image := remoteGIF(source)
	inv := Invocation{ImageMaxEdge: 2, ImageMaxBytes: int64(len(source)), Media: mediaFunc(func(context.Context, string, []byte) error {
		t.Error("invalid batch reached media store")
		return nil
	})}
	for name, bad := range map[string]map[string]string{
		"id":             {"id": media.ID(source)},
		"ref":            {"mime": image["mime"], "data": image["data"], "id": media.ID(source)},
		"path":           {"path": "/tmp/local.gif"},
		"extra":          {"mime": image["mime"], "data": image["data"], "url": "file:///tmp/local.gif"},
		"mime":           {"mime": "image/png", "data": image["data"]},
		"no mime":        {"data": image["data"]},
		"wrong case":     {"MIME": image["mime"], "data": image["data"]},
		"invalid base64": {"mime": image["mime"], "data": "???"},
		"linebreak":      {"mime": image["mime"], "data": image["data"] + "\n"},
		"truncated":      remoteGIF(source[:9]),
		"unsupported":    remoteGIF([]byte("secret")),
		"oversize":       remoteGIF(append(source, 1)),
		"long edge":      remoteGIF([]byte("GIF89a\x01\x00\x03\x00")),
	} {
		t.Run(name, func(t *testing.T) {
			refs, err := remoteImages(t.Context(), &inv, remoteImageData(t, image, bad))
			if refs != nil || err == nil || !strings.HasPrefix(err.Error(), "remote tool image 2") || strings.Contains(err.Error(), "local.gif") {
				t.Fatalf("refs=%+v err=%v", refs, err)
			}
		})
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if refs, err := remoteImages(ctx, &inv, remoteImageData(t, image)); refs != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled: %+v %v", refs, err)
	}
	for _, raw := range []string{`null`, `{}`, `[null]`, `[42]`} {
		if _, err := remoteImages(t.Context(), &inv, json.RawMessage(raw)); err == nil {
			t.Errorf("accepted %s", raw)
		}
	}
	images := make([]map[string]string, remoteImageCount+1)
	for i := range images {
		images[i] = image
	}
	if _, err := remoteImages(t.Context(), &inv, remoteImageData(t, images...)); err == nil || !strings.Contains(err.Error(), "8 images") {
		t.Fatalf("count: %v", err)
	}
	var writes int
	inv.Media = mediaFunc(func(_ context.Context, id string, data []byte) error {
		if !bytes.Equal(data, source) || id != media.ID(source) {
			t.Fatalf("wrong stored image %q %x", id, data)
		}
		writes++
		return nil
	})
	refs, err := remoteImages(t.Context(), &inv, remoteImageData(t, images[:remoteImageCount]...))
	if err != nil || len(refs) != remoteImageCount || writes == 0 || refs[0].Name != nil || refs[0].ID != media.ID(source) {
		t.Fatalf("at limit: %+v %v writes=%d", refs, err, writes)
	}
}

func TestRemoteImageTotalAndPartialWriteFailure(t *testing.T) {
	data := make([]byte, remoteImageBytes/2, remoteImageBytes/2+3)
	copy(data, "GIF89a\x01\x00\x01\x00")
	var writes int
	inv := Invocation{Media: mediaFunc(func(context.Context, string, []byte) error {
		writes++
		if writes == 2 {
			return os.ErrPermission
		}
		return nil
	})}
	first := remoteGIF(data)
	if refs, err := remoteImages(t.Context(), &inv, remoteImageData(t, first, remoteGIF(append(data, 1)))); err == nil || refs != nil || writes != 0 || !strings.Contains(err.Error(), "8388608 bytes") {
		t.Fatalf("total: %+v %v writes=%d", refs, err, writes)
	}
	if refs, err := remoteImages(t.Context(), &inv, remoteImageData(t, first, remoteGIF(append(data, 1, 2, 3)))); err == nil || refs != nil || writes != 0 || !strings.Contains(err.Error(), "8388608 bytes") {
		t.Fatalf("encoded size: %+v %v writes=%d", refs, err, writes)
	}
	data[len(data)-1] = 2
	if refs, err := remoteImages(t.Context(), &inv, remoteImageData(t, first, remoteGIF(data))); err == nil || refs != nil || writes != 2 || !strings.Contains(err.Error(), "persist image") {
		t.Fatalf("partial: %+v %v writes=%d", refs, err, writes)
	}
}

func TestRemoteImageWriteCancellationAndDeadline(t *testing.T) {
	for _, timeout := range []bool{false, true} {
		ctx, cancel := context.WithCancel(t.Context())
		registry := NewRegistry()
		remote := NewRemote(registry, func() time.Duration {
			if timeout {
				return 100 * time.Millisecond
			}
			return time.Second
		})
		var host *Host
		var err error
		image := remoteGIF([]byte("GIF89a\x01\x00\x01\x00"))
		host, err = remote.Attach("camera", senderFunc(func(_ context.Context, req RemoteRequest) error {
			if !remote.Resolve(host, req.CallID, RemoteReply{Media: remoteImageData(t, image, image)}) {
				t.Fatal("reply not accepted")
			}
			return nil
		}))
		if err != nil {
			cancel()
			t.Fatal(err)
		}
		if _, err := remote.RegisterBatch(host, []Spec{{Name: "Capture"}}); err != nil {
			cancel()
			t.Fatal(err)
		}
		writes := 0
		inv := Invocation{Media: mediaFunc(func(writeCtx context.Context, _ string, _ []byte) error {
			writes++
			if !timeout {
				cancel()
			}
			<-writeCtx.Done()
			return nil
		})}
		binding, _ := registry.Resolve("camera.Capture")
		out, err := binding.handler(ctx, inv, json.RawMessage(`{}`))
		cancel()
		remote.Drop(host, "closed")
		if err == nil || out.Media != nil || writes != 1 || timeout && !strings.Contains(err.Error(), "timed out") || !timeout && !errors.Is(err, context.Canceled) {
			t.Fatalf("timeout=%v out=%+v err=%v writes=%d", timeout, out, err, writes)
		}
	}
}

func TestRemoteRejectsInvalidImageThenAcceptsNextCall(t *testing.T) {
	registry := NewRegistry()
	remote := NewRemote(registry, nil)
	var host *Host
	var err error
	var calls int
	valid := remoteGIF([]byte("GIF89a\x01\x00\x01\x00"))
	host, err = remote.Attach("camera", senderFunc(func(_ context.Context, req RemoteRequest) error {
		calls++
		reply := RemoteReply{Result: "screen", Media: remoteImageData(t, valid)}
		if calls == 1 {
			reply.Media = remoteImageData(t, valid, remoteGIF([]byte("invalid")))
		}
		if !remote.Resolve(host, req.CallID, reply) || remote.Resolve(host, req.CallID, RemoteReply{Result: "duplicate"}) {
			t.Fatal("incorrect settlement")
		}
		return nil
	}))
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "done")
	refs, err := remote.RegisterBatch(host, []Spec{{Name: "Capture"}})
	if err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs(refs)
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	writes := 0
	inv := Invocation{Media: mediaFunc(func(context.Context, string, []byte) error { writes++; return nil })}
	bad := execute(t, snapshot, inv, "Capture", "")
	if bad.Success || len(bad.Media) != 0 || writes != 0 || !strings.Contains(bad.Content, "remote tool image 2") {
		t.Fatalf("invalid result %+v writes=%d", bad, writes)
	}
	good := execute(t, snapshot, inv, "Capture", "")
	if !good.Success || len(good.Media) != 1 || writes != 1 || good.Content != "screen" {
		t.Fatalf("retry result %+v writes=%d", good, writes)
	}
}
