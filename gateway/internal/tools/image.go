package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"unicode/utf16"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
)

const (
	DefaultImageMaxBytes = 4718592
	imageFormats         = "gif/jpeg/png/webp"
)

func readImage(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	var args struct {
		Path string `json:"path"`
	}
	if err := decodeArgs(raw, &args, "path"); err != nil {
		return Output{}, err
	}
	if !inv.Vision {
		return Output{}, ToolError(noVisionMessage(inv.Model, inv.ModelProviders))
	}
	path := resolvePath(inv.CWD, args.Path)
	info, err := os.Stat(path)
	if err != nil {
		return Output{}, fail("ReadImage: %s: %s", path, fileReason(err))
	}
	if info.IsDir() {
		return Output{}, fail("ReadImage: %s: Is a directory", path)
	}
	if info.Size() == 0 {
		return Output{}, fail("ReadImage: %s: empty file (0 bytes)", path)
	}
	if inv.Images.Inspect == nil || inv.Images.FormatSize == nil || inv.Images.Envelope == nil {
		return Output{}, fail("ReadImage: no image codec is mounted for this session")
	}
	maxBytes := inv.ImageMaxBytes
	if maxBytes <= 0 {
		maxBytes = DefaultImageMaxBytes
	}
	if info.Size() > maxBytes {
		return Output{}, imageTooLarge(inv.Images, path, info.Size(), maxBytes)
	}
	readLimit := maxBytes
	if readLimit < math.MaxInt64 {
		readLimit++
	}
	data, err := readBytes(ctx, path, readLimit)
	if err != nil {
		return Output{}, fail("ReadImage: %s: %s", path, fileReason(err))
	}
	size := int64(len(data))
	if size > maxBytes {
		return Output{}, imageTooLarge(inv.Images, path, size, maxBytes)
	}
	header := inv.Images.Inspect(data)
	kind := header.MIME
	convert := "sips -s format png " + shellQuote(path) + " --out " + shellQuote(path+".png")
	if kind == "" {
		return Output{}, fail("ReadImage: %s: not a supported image (%s expected; detected from file content, not from the extension). Convert it first, e.g.: %s", path, imageFormats, convert)
	}
	w, h := header.Width, header.Height
	label := strings.TrimPrefix(kind, "image/")
	if w <= 0 || h <= 0 {
		if header.AppleCgBI {
			return Output{}, fail("ReadImage: %s: Apple CgBI PNG variant — dimensions cannot be read by this tool (non-standard layout: the CgBI chunk precedes IHDR). Convert it first, e.g.: %s", path, convert)
		}
		return Output{}, fail("ReadImage: %s: image header is truncated or corrupt (cannot parse %s dimensions)", path, label)
	}
	maxEdge := inv.ImageMaxEdge
	if maxEdge <= 0 {
		maxEdge = media.DefaultMaxEdge
	}
	if max(w, h) > maxEdge {
		return Output{}, fail("ReadImage: %s: %s. Downscale it first, then read the smaller file, e.g.: sips -Z %d %s --out %s",
			path, media.LongEdgePhrase(w, h, maxEdge), min(1568, maxEdge), shellQuote(path), shellQuote(path+".small.png"))
	}
	if inv.Media == nil {
		return Output{}, fail("ReadImage: no media store is mounted for this session — images cannot be attached")
	}
	name := filepath.Base(path)
	if utf8.RuneCountInString(name) > 255 {
		return Output{}, fail("ReadImage: %s: image name exceeds the 255 character limit", path)
	}
	ref := conversation.MediaRef{ID: header.ID, MIME: kind, Bytes: size, Width: w, Height: h, Name: &name}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	if err := inv.Media.WriteMedia(ctx, ref.ID, data); err != nil {
		return Output{}, fail("ReadImage: %s: failed to persist image bytes: %s", path, fileReason(err))
	}
	text := inv.Images.Envelope(path, ref, info.ModTime().Unix())
	return Output{Content: text, Media: []conversation.MediaRef{ref}}, nil
}

func imageTooLarge(codec ImageCodec, path string, size, limit int64) error {
	return fail("ReadImage: %s: %s exceeds the %s per-image limit (config images.max_bytes). Downscale it first, then read the smaller file, e.g.: sips -Z 1568 %s --out %s", path, codec.FormatSize(size), codec.FormatSize(limit), shellQuote(path), shellQuote(path+".small.png"))
}

var shellSafe = regexp.MustCompile(`^[a-zA-Z0-9_@%+=:,./-]+$`)

func shellQuote(path string) string {
	if shellSafe.MatchString(path) {
		return path
	}
	return "'" + strings.ReplaceAll(path, "'", `'"'"'`) + "'"
}

func noVisionMessage(model string, providers []ModelProvider) string {
	provider := "<your-provider>"
	if len(providers) == 1 {
		provider = providers[0].Name
	}
	var text strings.Builder
	fmt.Fprintf(&text, "ReadImage: model '%s' does not declare vision capability — images cannot be attached. No file was read.\n", model)
	fmt.Fprintf(&text, "To enable it, declare vision for '%s' in config.yaml, e.g.:\n", model)
	fmt.Fprintf(&text, "  providers:\n    - name: %s\n      models:\n        - name: %s\n          capabilities: {vision: true}", provider, quoteModel(model))
	if len(providers) == 1 {
		if sibling := providers[0].VisionSibling; sibling != "" {
			fmt.Fprintf(&text, "\nAlternatively, switch to a model that declares vision (e.g. '%s' in provider '%s').", sibling, provider)
		}
	} else {
		reason := "is not declared by any provider in the current config"
		if len(providers) > 1 {
			reason = "is declared by several providers"
		}
		fmt.Fprintf(&text, "\nNote: '%s' %s — %s above stands for the provider this session actually uses.", model, reason, provider)
	}
	return text.String()
}

func quoteModel(model string) string {
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	_ = encoder.Encode(model)
	var out strings.Builder
	for _, r := range strings.TrimSuffix(buffer.String(), "\n") {
		switch {
		case r >= 0x10000:
			high, low := utf16.EncodeRune(r)
			fmt.Fprintf(&out, `\u%04x\u%04x`, high, low)
		case r >= 0x7f:
			fmt.Fprintf(&out, `\u%04x`, r)
		default:
			out.WriteRune(r)
		}
	}
	return out.String()
}

func isImageMIME(kind string) bool {
	switch kind {
	case "image/png", "image/jpeg", "image/gif", "image/webp":
		return true
	default:
		return false
	}
}
