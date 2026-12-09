package tools

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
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
)

const (
	DefaultImageMaxBytes = 4718592
	imageFormats         = "gif/jpeg/png/webp"
	pngSignature         = "\x89PNG\r\n\x1a\n"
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
	maxBytes := inv.ImageMaxBytes
	if maxBytes <= 0 {
		maxBytes = DefaultImageMaxBytes
	}
	if info.Size() > maxBytes {
		return Output{}, imageTooLarge(path, info.Size(), maxBytes)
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
		return Output{}, imageTooLarge(path, size, maxBytes)
	}
	kind := sniffImage(data)
	convert := "sips -s format png " + shellQuote(path) + " --out " + shellQuote(path+".png")
	if kind == "" {
		return Output{}, fail("ReadImage: %s: not a supported image (%s expected; detected from file content, not from the extension). Convert it first, e.g.: %s", path, imageFormats, convert)
	}
	w, h := dimensions(data, kind)
	label := strings.TrimPrefix(kind, "image/")
	if w <= 0 || h <= 0 {
		if kind == "image/png" && len(data) >= 16 && string(data[12:16]) == "CgBI" {
			return Output{}, fail("ReadImage: %s: Apple CgBI PNG variant — dimensions cannot be read by this tool (non-standard layout: the CgBI chunk precedes IHDR). Convert it first, e.g.: %s", path, convert)
		}
		return Output{}, fail("ReadImage: %s: image header is truncated or corrupt (cannot parse %s dimensions)", path, label)
	}
	if inv.Media == nil {
		return Output{}, fail("ReadImage: no media store is mounted for this session — images cannot be attached")
	}
	name := filepath.Base(path)
	if utf8.RuneCountInString(name) > 255 {
		return Output{}, fail("ReadImage: %s: image name exceeds the 255 character limit", path)
	}
	ref := conversation.MediaRef{ID: fmt.Sprintf("%x", sha256.Sum256(data)), MIME: kind, Bytes: size, Width: w, Height: h, Name: &name}
	if err := ctx.Err(); err != nil {
		return Output{}, err
	}
	if err := inv.Media.WriteMedia(ctx, ref.ID, data); err != nil {
		return Output{}, fail("ReadImage: %s: failed to persist image bytes: %s", path, fileReason(err))
	}
	text := fmt.Sprintf("[image: %s | %s %dx%d | %s | id %s | mtime %d]", path, label, w, h, formatSize(size), ref.ID[:8], info.ModTime().Unix())
	return Output{Content: text, Media: []conversation.MediaRef{ref}}, nil
}

func imageTooLarge(path string, size, limit int64) error {
	return fail("ReadImage: %s: %s exceeds the %s per-image limit (config images.max_bytes). Downscale it first, then read the smaller file, e.g.: sips -Z 1568 %s --out %s", path, formatSize(size), formatSize(limit), shellQuote(path), shellQuote(path+".small.png"))
}

func formatSize(n int64) string {
	const kib = 1024
	if n < kib {
		return fmt.Sprintf("%d bytes", n)
	}
	if kb := float64(n) / kib; math.RoundToEven(kb*10) < kib*10 {
		return fmt.Sprintf("%.1f KB", kb)
	}
	return fmt.Sprintf("%.1f MB", float64(n)/(kib*kib))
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

func sniffImage(data []byte) string {
	switch {
	case bytes.HasPrefix(data, []byte(pngSignature)):
		return "image/png"
	case bytes.HasPrefix(data, []byte("\xff\xd8\xff")):
		return "image/jpeg"
	case bytes.HasPrefix(data, []byte("GIF87a")) || bytes.HasPrefix(data, []byte("GIF89a")):
		return "image/gif"
	case len(data) >= 12 && string(data[:4]) == "RIFF" && string(data[8:12]) == "WEBP":
		return "image/webp"
	default:
		return ""
	}
}

func dimensions(data []byte, kind string) (int64, int64) {
	switch kind {
	case "image/png":
		if len(data) >= 24 && string(data[12:16]) == "IHDR" {
			return int64(binary.BigEndian.Uint32(data[16:20])), int64(binary.BigEndian.Uint32(data[20:24]))
		}
	case "image/gif":
		if len(data) >= 10 {
			return int64(binary.LittleEndian.Uint16(data[6:8])), int64(binary.LittleEndian.Uint16(data[8:10]))
		}
	case "image/jpeg":
		return jpegDimensions(data)
	case "image/webp":
		return webpDimensions(data)
	}
	return 0, 0
}

func jpegDimensions(data []byte) (int64, int64) {
	for i := 2; i+1 < len(data); {
		if data[i] != 0xff {
			break
		}
		marker := data[i+1]
		switch {
		case marker == 0xff:
			i++
			continue
		case marker <= 1 || marker >= 0xd0 && marker <= 0xd9:
			i += 2
			continue
		case marker == 0xda || i+4 > len(data):
			return 0, 0
		}
		segment := int(binary.BigEndian.Uint16(data[i+2 : i+4]))
		if segment < 2 || i+2+segment > len(data) {
			break
		}
		if marker >= 0xc0 && marker <= 0xcf && marker != 0xc4 && marker != 0xc8 && marker != 0xcc {
			if segment < 7 {
				break
			}
			return int64(binary.BigEndian.Uint16(data[i+7 : i+9])), int64(binary.BigEndian.Uint16(data[i+5 : i+7]))
		}
		i += 2 + segment
	}
	return 0, 0
}

func webpDimensions(data []byte) (int64, int64) {
	if len(data) < 16 {
		return 0, 0
	}
	switch string(data[12:16]) {
	case "VP8X":
		if len(data) >= 30 {
			return 1 + uint24(data[24:27]), 1 + uint24(data[27:30])
		}
	case "VP8L":
		if len(data) >= 25 && data[20] == 0x2f {
			packed := binary.LittleEndian.Uint32(data[21:25])
			return 1 + int64(packed&0x3fff), 1 + int64((packed>>14)&0x3fff)
		}
	case "VP8 ":
		if len(data) >= 30 && string(data[23:26]) == "\x9d\x01\x2a" {
			return int64(binary.LittleEndian.Uint16(data[26:28]) & 0x3fff), int64(binary.LittleEndian.Uint16(data[28:30]) & 0x3fff)
		}
	}
	return 0, 0
}

func uint24(raw []byte) int64 { return int64(raw[0]) | int64(raw[1])<<8 | int64(raw[2])<<16 }
