package tools

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
)

const (
	remoteImageCount = 8
	remoteImageBytes = 8 << 20
)

// Decode only after settlement, outside the registry lock. Validate the whole
// batch before the first write, and publish references only after the last.
func remoteImages(ctx context.Context, inv *Invocation, raw json.RawMessage) ([]conversation.MediaRef, error) {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if token, err := decoder.Token(); err != nil || token != json.Delim('[') {
		return nil, fail("remote tool media must be an array of images")
	}
	maxBytes, maxEdge := inv.ImageMaxBytes, inv.ImageMaxEdge
	if maxBytes <= 0 {
		maxBytes = DefaultImageMaxBytes
	}
	if maxEdge <= 0 {
		maxEdge = media.DefaultMaxEdge
	}
	remaining := remoteImageBytes
	var refs []conversation.MediaRef
	var images [][]byte
	for decoder.More() {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if len(refs) == remoteImageCount {
			return nil, fail("remote tool media exceeds %d images", remoteImageCount)
		}
		var image struct {
			MIME string `json:"mime"`
			Data string `json:"data"`
		}
		index := len(refs) + 1
		if decoder.Decode(&image) != nil || image.MIME == "" || image.Data == "" {
			return nil, fail("remote tool image %d requires only mime and base64 data", index)
		}
		if len(image.Data) > base64.StdEncoding.EncodedLen(remaining) {
			return nil, fail("remote tool media exceeds %d bytes", remoteImageBytes)
		}
		data, err := base64.StdEncoding.Strict().DecodeString(image.Data)
		if err != nil || strings.ContainsAny(image.Data, "\r\n") {
			return nil, fail("remote tool image %d has invalid base64 data", index)
		}
		remaining -= len(data)
		if remaining < 0 {
			return nil, fail("remote tool media exceeds %d bytes", remoteImageBytes)
		}
		ref, err := media.UploadImageRefWithLimits(data, maxBytes, maxEdge, "")
		if err != nil {
			return nil, fail("remote tool image %d: %v", index, err)
		}
		if ref.MIME != image.MIME {
			return nil, fail("remote tool image %d MIME does not match content", index)
		}
		images = append(images, data)
		refs = append(refs, ref)
	}
	for i, ref := range refs {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if inv.Media == nil || inv.Media.WriteMedia(ctx, ref.ID, images[i]) != nil {
			return nil, fail("remote tool image %d: failed to persist image bytes", i+1)
		}
	}
	return refs, nil
}
