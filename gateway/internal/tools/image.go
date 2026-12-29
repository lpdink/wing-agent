package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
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

const DefaultImageMaxBytes = 4718592

// Keep the probe and the remaining bytes on the same checked file descriptor.
func attachImage(ctx context.Context, inv Invocation, file *os.File, info os.FileInfo, prefix []byte) (Output, error) {
	if !inv.Vision {
		return Output{}, ToolError(noVisionMessage(inv.Model, inv.ModelProviders))
	}
	path := file.Name()
	if inv.Images.Inspect == nil || inv.Images.FormatSize == nil || inv.Images.Envelope == nil {
		return Output{}, fail("read_file: no image codec is mounted for this session")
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
	reader := io.MultiReader(bytes.NewReader(prefix), file)
	data, err := io.ReadAll(io.LimitReader(contextReader{ctx, reader}, readLimit))
	if err != nil {
		return Output{}, fail("read_file: %s: %s", path, fileReason(err))
	}
	size := int64(len(data))
	if size > maxBytes {
		return Output{}, imageTooLarge(inv.Images, path, size, maxBytes)
	}
	header := inv.Images.Inspect(data)
	kind := header.MIME
	convert := "sips -s format png " + shellQuote(path) + " --out " + shellQuote(path+".png")
	if kind == "" {
		return Output{}, fail("read_file: %s: not a supported image (%s expected; detected from file content, not from the extension). Convert it first, e.g.: %s", path, media.SupportedFormats, convert)
	}
	w, h := header.Width, header.Height
	label := strings.TrimPrefix(kind, "image/")
	if w <= 0 || h <= 0 {
		if header.AppleCgBI {
			return Output{}, fail("read_file: %s: Apple CgBI PNG variant — dimensions cannot be read by this tool (non-standard layout: the CgBI chunk precedes IHDR). Convert it first, e.g.: %s", path, convert)
		}
		return Output{}, fail("read_file: %s: image header is truncated or corrupt (cannot parse %s dimensions)", path, label)
	}
	maxEdge := inv.ImageMaxEdge
	if maxEdge <= 0 {
		maxEdge = media.DefaultMaxEdge
	}
	if max(w, h) > maxEdge {
		return Output{}, fail("read_file: %s: %s. Downscale it first, then read the smaller file, e.g.: sips -Z %d %s --out %s",
			path, media.LongEdgePhrase(w, h, maxEdge), min(1568, maxEdge), shellQuote(path), shellQuote(path+".small.png"))
	}
	if inv.Media == nil {
		return Output{}, fail("read_file: no media store is mounted for this session — images cannot be attached")
	}
	name := filepath.Base(path)
	if utf8.RuneCountInString(name) > media.NameMaxLength {
		return Output{}, fail("read_file: %s: image name exceeds the %d character limit", path, media.NameMaxLength)
	}
	ref := conversation.MediaRef{ID: header.ID, MIME: kind, Bytes: size, Width: w, Height: h, Name: &name}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	if err := inv.Media.WriteMedia(ctx, ref.ID, data); err != nil {
		return Output{}, fail("read_file: %s: failed to persist image bytes: %s", path, fileReason(err))
	}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	text := inv.Images.Envelope(path, ref, info.ModTime().Unix())
	return Output{Content: text, Media: []conversation.MediaRef{ref}}, nil
}

func imageTooLarge(codec ImageCodec, path string, size, limit int64) error {
	return fail("read_file: %s: %s exceeds the %s per-image limit (config images.max_bytes). Downscale it first, then read the smaller file, e.g.: sips -Z 1568 %s --out %s", path, codec.FormatSize(size), codec.FormatSize(limit), shellQuote(path), shellQuote(path+".small.png"))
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
	fmt.Fprintf(&text, "read_file: images require vision. The model '%s' does not declare vision capability. No image was stored.\n", model)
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
