// Package media identifies image bytes and plans their inclusion in model requests.
package media

import (
	"bytes"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"math"
	"math/bits"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const (
	SupportedFormats = "gif/jpeg/png/webp"
	NameMaxLength    = 255
	DefaultMaxEdge   = 8000
	pngSignature     = "\x89PNG\r\n\x1a\n"
)

func ID(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func SniffImageMIME(data []byte) string {
	switch {
	case bytes.HasPrefix(data, []byte(pngSignature)):
		return "image/png"
	case bytes.HasPrefix(data, []byte("\xff\xd8\xff")):
		return "image/jpeg"
	case bytes.HasPrefix(data, []byte("GIF87a")), bytes.HasPrefix(data, []byte("GIF89a")):
		return "image/gif"
	case len(data) >= 12 && string(data[:4]) == "RIFF" && string(data[8:12]) == "WEBP":
		return "image/webp"
	}
	return ""
}

func IsAppleCgBIPNG(data []byte) bool {
	return len(data) >= 16 && bytes.HasPrefix(data, []byte(pngSignature)) && string(data[12:16]) == "CgBI"
}

// ImageDimensions reads only the header and returns false for an unusable size.
func ImageDimensions(data []byte, mime string) (width, height int64, ok bool) {
	switch mime {
	case "image/png":
		if len(data) >= 24 && string(data[12:16]) == "IHDR" {
			width = int64(binary.BigEndian.Uint32(data[16:20]))
			height = int64(binary.BigEndian.Uint32(data[20:24]))
		}
	case "image/gif":
		if len(data) >= 10 {
			width = int64(binary.LittleEndian.Uint16(data[6:8]))
			height = int64(binary.LittleEndian.Uint16(data[8:10]))
		}
	case "image/jpeg":
		width, height = jpegDimensions(data)
	case "image/webp":
		width, height = webpDimensions(data)
	}
	if width <= 0 || height <= 0 {
		return 0, 0, false
	}
	return width, height, true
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
		case marker == 0 || marker == 1 || marker >= 0xd0 && marker <= 0xd9:
			i += 2
			continue
		case marker == 0xda || len(data)-i < 4:
			return 0, 0
		}
		size := int(binary.BigEndian.Uint16(data[i+2 : i+4]))
		if size < 2 || size > len(data)-i-2 {
			break
		}
		switch marker {
		case 0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf:
			if size < 7 {
				return 0, 0
			}
			return int64(binary.BigEndian.Uint16(data[i+7 : i+9])), int64(binary.BigEndian.Uint16(data[i+5 : i+7]))
		}
		i += 2 + size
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
			le24 := func(b []byte) int64 { return int64(b[0]) | int64(b[1])<<8 | int64(b[2])<<16 }
			return le24(data[24:27]) + 1, le24(data[27:30]) + 1
		}
	case "VP8L":
		if len(data) >= 25 && data[20] == 0x2f {
			packed := binary.LittleEndian.Uint32(data[21:25])
			return int64(packed&0x3fff) + 1, int64(packed>>14&0x3fff) + 1
		}
	case "VP8 ":
		if len(data) >= 30 && string(data[23:26]) == "\x9d\x01\x2a" {
			return int64(binary.LittleEndian.Uint16(data[26:28]) & 0x3fff), int64(binary.LittleEndian.Uint16(data[28:30]) & 0x3fff)
		}
	}
	return 0, 0
}

func ImageMIMELabel(mime string) string {
	switch mime {
	case "image/png", "image/gif", "image/jpeg", "image/webp":
		return strings.TrimPrefix(mime, "image/")
	default:
		return mime
	}
}

func FormatSize(n int64) string {
	const mib = 1 << 20
	if n < 1024 {
		return fmt.Sprintf("%d bytes", n)
	}
	if n < mib {
		kb := fmt.Sprintf("%.1f", float64(n)/1024)
		if kb != "1024.0" {
			return kb + " KB"
		}
	}
	return fmt.Sprintf("%.1f MB", float64(n)/mib)
}

func ImageEnvelope(path string, ref conversation.MediaRef, mtime int64) string {
	return fmt.Sprintf("[image: %s | %s %dx%d | %s | id %.8s | mtime %d]", path, ImageMIMELabel(ref.MIME), ref.Width, ref.Height, FormatSize(ref.Bytes), ref.ID, mtime)
}

// EstimateImageTokens returns ceil(width*height/750). Historical nonpositive
// dimensions count as zero and estimates above the result range saturate.
func EstimateImageTokens(ref conversation.MediaRef) int64 {
	if ref.Width <= 0 || ref.Height <= 0 {
		return 0
	}
	hi, lo := bits.Mul64(uint64(ref.Width), uint64(ref.Height))
	const pixelsPerToken = 750
	if hi >= pixelsPerToken {
		return math.MaxInt64
	}
	whole, rest := bits.Div64(hi, lo, pixelsPerToken)
	if whole >= math.MaxInt64 {
		return math.MaxInt64
	}
	if rest != 0 {
		whole++
	}
	return int64(whole)
}

func TooLargeMessage(n, limit int64) string {
	return fmt.Sprintf("image too large: %s exceeds the %s per-image limit (config images.max_bytes)", FormatSize(n), FormatSize(limit))
}

func LongEdgePhrase(width, height, limit int64) string {
	return fmt.Sprintf("%dx%d exceeds the %d px long-edge limit (config images.max_edge)", width, height, limit)
}

// UploadImageRef validates uploads using the standard image edge limit.
func UploadImageRef(data []byte, maxBytes int64, name string) (conversation.MediaRef, error) {
	return UploadImageRefWithLimits(data, maxBytes, DefaultMaxEdge, name)
}

// UploadImageRefWithLimits validates uploaded bytes before the caller writes them to storage.
func UploadImageRefWithLimits(data []byte, maxBytes, maxEdge int64, name string) (conversation.MediaRef, error) {
	var ref conversation.MediaRef
	n := int64(len(data))
	if n == 0 {
		return ref, fmt.Errorf("empty request body: expected image bytes (%s, detected by content)", SupportedFormats)
	}
	if n > maxBytes {
		return ref, fmt.Errorf("%s", TooLargeMessage(n, maxBytes))
	}
	if size := utf8.RuneCountInString(name); size > NameMaxLength {
		return ref, fmt.Errorf("image name too long: %d characters exceeds the %d character limit", size, NameMaxLength)
	}
	mime := SniffImageMIME(data)
	if mime == "" {
		return ref, fmt.Errorf("not a supported image (%s expected; detected from content, not from the file extension)", SupportedFormats)
	}
	width, height, ok := ImageDimensions(data, mime)
	if !ok {
		if IsAppleCgBIPNG(data) {
			//lint:ignore ST1005 Preserve the Python gateway's upload error detail.
			return ref, fmt.Errorf("Apple CgBI PNG variant — dimensions cannot be read (non-standard layout: the CgBI chunk precedes IHDR; the file itself is valid). Convert it first, e.g.: sips -s format png <file> --out <file>.png")
		}
		return ref, fmt.Errorf("cannot read %s image dimensions (header truncated or corrupt)", ImageMIMELabel(mime))
	}
	if max(width, height) > maxEdge {
		return ref, fmt.Errorf("image too large in pixels: %s", LongEdgePhrase(width, height, maxEdge))
	}
	ref = conversation.MediaRef{ID: ID(data), MIME: mime, Bytes: n, Width: width, Height: height}
	if name != "" {
		ref.Name = &name
	}
	return ref, nil
}
