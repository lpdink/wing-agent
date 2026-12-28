package terminal

import "bytes"

const (
	historyBytes = 8 << 20
	historyLines = 5000
	historyBlock = 8 << 10
	resetScreen  = "\x1b[0m\x1b[2J\x1b[H"
	truncated    = "\x1b[2m—— 更早的历史已滚出 ——\x1b[0m\r\n"
)

// history uses absolute offsets to evict bytes and newline positions together.
type history struct {
	chunks      [][]byte
	newlines    []int64
	head, start int64
	end         int64
	truncated   bool
}

func (h *history) append(data []byte) {
	if len(data) == 0 {
		return
	}
	switch last := len(h.chunks) - 1; {
	case len(data) >= historyBlock:
		chunk := bytes.Clone(data)
		h.chunks = append(h.chunks, chunk[:len(chunk):len(chunk)])
	case last >= 0 && len(h.chunks[last])+len(data) <= cap(h.chunks[last]):
		h.chunks[last] = append(h.chunks[last], data...)
	default:
		block := make([]byte, len(data), historyBlock)
		copy(block, data)
		h.chunks = append(h.chunks, block)
	}
	for start := 0; start < len(data); {
		lineEnd := bytes.IndexByte(data[start:], '\n')
		if lineEnd < 0 {
			break
		}
		h.newlines = append(h.newlines, h.end+int64(start+lineEnd))
		start += lineEnd + 1
	}
	h.end += int64(len(data))
	start := max(h.start, h.end-historyBytes)
	lastRemoved := int64(-1)
	for len(h.newlines) != 0 && h.newlines[0] < start {
		lastRemoved = h.newlines[0]
		h.newlines = h.newlines[1:]
	}
	if start > h.start && lastRemoved != start-1 && len(h.newlines) != 0 {
		start = h.newlines[0] + 1
		h.newlines = h.newlines[1:]
	}
	lines := len(h.newlines)
	if start < h.end && data[len(data)-1] != '\n' {
		lines++
	}
	if extra := lines - historyLines; extra > 0 {
		start = h.newlines[extra-1] + 1
		h.newlines = h.newlines[extra:]
	}
	for len(h.chunks) != 0 {
		chunk := h.chunks[0]
		end := h.head + int64(len(chunk))
		for start > 0 && start < end && chunk[start-h.head]&0xc0 == 0x80 {
			start++
		}
		if start < end {
			break
		}
		h.head = end
		h.chunks[0] = nil
		h.chunks = h.chunks[1:]
	}
	h.truncated = h.truncated || start > h.start
	h.start = start
}

func (h *history) replay() []byte {
	prefix := resetScreen
	if h.truncated {
		prefix += truncated
	}
	result := make([]byte, 0, len(prefix)+int(h.end-h.start))
	result = append(result, prefix...)
	if len(h.chunks) > 0 {
		result = append(result, h.chunks[0][h.start-h.head:]...)
		for _, chunk := range h.chunks[1:] {
			result = append(result, chunk...)
		}
	}
	return result
}
