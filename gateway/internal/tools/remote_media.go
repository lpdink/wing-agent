package tools

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"encoding/json/jsontext"
	jsonv2 "encoding/json/v2"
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
	decoder := jsontext.NewDecoder(bytes.NewReader(raw))
	if token, err := decoder.ReadToken(); err != nil || token.Kind() != jsontext.KindBeginArray {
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
	for decoder.PeekKind() != jsontext.KindEndArray {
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
		if jsonv2.UnmarshalDecode(decoder, &image, jsonv2.RejectUnknownMembers(true)) != nil || image.MIME == "" || image.Data == "" {
			return nil, fail("remote tool image %d requires only mime and base64 data", index)
		}
		if len(image.Data) > base64.StdEncoding.EncodedLen(remaining) {
			return nil, fail("remote tool media exceeds %d bytes", remoteImageBytes)
		}
		if maxBytes < int64(remaining) && len(image.Data) > base64.StdEncoding.EncodedLen(int(maxBytes)) {
			return nil, fail("remote tool image %d exceeds the %d byte per-image limit", index, maxBytes)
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
