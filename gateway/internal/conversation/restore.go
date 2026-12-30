package conversation

import (
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	"io"
	"slices"
	"unicode/utf8"
)

// TurnEnd holds only the facts needed to reconcile session metadata. Even a
// missing timestamp or empty subtype stops the search for an earlier result.
type TurnEnd struct {
	Timestamp string
	Subtype   string
}

func (node Node) turnEnd() *TurnEnd {
	if node.Event == nil || node.Event.Type != "turn_result" {
		return nil
	}
	return &TurnEnd{node.Event.Timestamp, textField(node.Event.Payload, "subtype")}
}

// TurnEnd finds the last reachable completion in the installed window.
func (chain *Chain) TurnEnd() *TurnEnd {
	for _, node := range slices.Backward(chain.RetainedHistory()) {
		if end := node.turnEnd(); end != nil {
			return end
		}
	}
	return nil
}

// Restore builds the active-only chain after a full streaming decode.
func (d *HistoryDecoder) Restore() (*Chain, *TurnEnd) {
	chain := activeChainFrom(d.Chain())
	return chain, chain.TurnEnd()
}

// RetainedTurnEnd follows summary links through every decoded node.
func (d *HistoryDecoder) RetainedTurnEnd() *TurnEnd {
	return d.Chain().TurnEnd()
}

// WindowSource exposes one fixed plain-JSONL snapshot for reverse locating.
type WindowSource interface {
	Size() int64
	Reverse(func(line []byte, start int64) bool) error
	ScanFrom(start int64, yield func(json.RawMessage) bool) error
}

// RestoreWindow locates the contiguous range covering the active chain from
// the tail, then decodes only that range in original order so tool pairing and
// orphan filtering stay identical. A nil chain declines to the streaming path.
func RestoreWindow(source WindowSource) (*Chain, *TurnEnd, error) {
	if source.Size() == 0 {
		return installActive(nil, "", nil), nil, nil
	}
	start, blocks, lines, found, err := locateWindowStart(source)
	if err != nil || !found {
		return nil, nil, err
	}
	var decoder HistoryDecoder
	for i := len(lines) - 1; i >= 0; i-- {
		ref := lines[i]
		line := blocks[ref.block][ref.start:ref.end]
		if err := decoder.AppendLine(json.RawMessage(line)); err != nil && !validStoredLine(line) {
			// Storage normalizes legacy non-finite numbers; reread this range
			// through the storage view only when raw bytes are not JSON.
			var fallback HistoryDecoder
			if err := source.ScanFrom(start, func(line json.RawMessage) bool {
				_ = fallback.AppendLine(line)
				return true
			}); err != nil {
				return nil, nil, err
			}
			chain, end := fallback.Restore()
			return chain, end, nil
		}
	}
	blocks, lines = nil, nil
	chain, end := decoder.Restore()
	return chain, end, nil
}

func validStoredLine(line []byte) bool {
	return len(line) != 0 && line[0] == '{' && utf8.Valid(line) && json.Valid(line)
}

type cachedLine struct {
	block, start, end int
}

// locateWindowStart walks physical lines backwards, taking the nearest valid
// node and then the parent links to the active chain root. Other branches are
// passed over; unzip links never extend the model window. Lines from the root
// to the confirmed end are retained in fixed blocks for one-pass decoding.
func locateWindowStart(source WindowSource) (int64, [][]byte, []cachedLine, bool, error) {
	var (
		started  bool
		start    int64
		blocks   [][]byte
		lines    []cachedLine
		needed   []byte
		neededAt []byte
	)
	appendLine := func(data []byte) {
		const blockSize = 64 << 10
		last := len(blocks) - 1
		if last < 0 || cap(blocks[last])-len(blocks[last]) < len(data) {
			size := blockSize
			if len(data) > size {
				size = len(data)
			}
			blocks = append(blocks, make([]byte, 0, size))
			last = len(blocks) - 1
		}
		begin := len(blocks[last])
		blocks[last] = append(blocks[last], data...)
		lines = append(lines, cachedLine{block: last, start: begin, end: len(blocks[last])})
	}
	err := source.Reverse(func(line []byte, lineStart int64) bool {
		trimmed := bytes.TrimSpace(line)
		if len(trimmed) == 0 {
			return true
		}
		appendLine(trimmed)
		if !started {
			node, ok := DecodeHistoryLine(trimmed)
			if !ok {
				return true
			}
			id, parent, _ := node.links()
			if id == "" {
				return true
			}
			started, start = true, lineStart
			neededAt = append(neededAt[:0], parent...)
			needed = neededAt
			return len(needed) != 0
		}
		uuid, parent, ok := fastLinks(trimmed)
		if !ok {
			row, err := ParseRecord(trimmed)
			if err != nil {
				return true
			}
			var text string
			if json.Unmarshal(row["uuid"], &text) == nil {
				uuid = []byte(text)
			} else {
				uuid = nil
			}
			text = ""
			if json.Unmarshal(row["parent_uuid"], &text) == nil {
				parent = []byte(text)
			} else {
				parent = nil
			}
		}
		if !bytes.Equal(uuid, needed) {
			return true
		}
		start = lineStart
		neededAt = append(neededAt[:0], parent...)
		needed = neededAt
		return len(needed) != 0
	})
	if err != nil {
		return 0, nil, nil, false, err
	}
	// A chain whose root parent is absent in the file still starts at its
	// earliest matched ancestor; only absence of any valid node declines.
	return start, blocks, lines, started, nil
}

// DecodeHistoryLine reads one scan record for tail, target and pending checks.
func DecodeHistoryLine(line json.RawMessage) (Node, bool) {
	var decoder recordDecoder
	row, err := decoder.borrow(line)
	if err != nil {
		return Node{}, false
	}
	node, err := DecodeNode(row)
	return node, err == nil
}

// fastLinks extracts top-level uuid and parent_uuid without decoding values.
// Escapes, duplicate oddities or other non-canonical JSON decline to ParseRecord.
func fastLinks(line []byte) (uuid, parent []byte, ok bool) {
	i := skipSpace(line, 0)
	if i >= len(line) || line[i] != '{' {
		return nil, nil, false
	}
	i = skipSpace(line, i+1)
	if i < len(line) && line[i] == '}' {
		i = skipSpace(line, i+1)
		return nil, nil, i == len(line)
	}
	for {
		if i < 0 || i >= len(line) || line[i] != '"' {
			return nil, nil, false
		}
		keyEnd, valid := scanSimpleString(line, i)
		if !valid {
			return nil, nil, false
		}
		key := line[i+1 : keyEnd]
		i = skipSpace(line, keyEnd+1)
		if i >= len(line) || line[i] != ':' {
			return nil, nil, false
		}
		i = skipSpace(line, i+1)
		switch {
		case bytes.Equal(key, []byte("uuid")):
			value, next, valid := scanLinkValue(line, i)
			if !valid {
				return nil, nil, false
			}
			uuid, i = value, next
		case bytes.Equal(key, []byte("parent_uuid")):
			value, next, valid := scanLinkValue(line, i)
			if !valid {
				return nil, nil, false
			}
			parent, i = value, next
		default:
			next, valid := skipJSONValue(line, i)
			if !valid {
				return nil, nil, false
			}
			i = next
		}
		i = skipSpace(line, i)
		if i >= len(line) {
			return nil, nil, false
		}
		switch line[i] {
		case ',':
			i = skipSpace(line, i+1)
		case '}':
			i = skipSpace(line, i+1)
			return uuid, parent, i == len(line)
		default:
			return nil, nil, false
		}
	}
}

func skipSpace(line []byte, i int) int {
	for i < len(line) {
		switch line[i] {
		case ' ', '\t', '\r', '\n':
			i++
		default:
			return i
		}
	}
	return i
}

// scanSimpleString accepts an unescaped JSON string and returns its closing quote.
func scanSimpleString(line []byte, i int) (int, bool) {
	if i >= len(line) || line[i] != '"' {
		return 0, false
	}
	for j := i + 1; j < len(line); j++ {
		switch line[j] {
		case '"':
			return j, true
		case '\\':
			return 0, false
		default:
			if line[j] < 0x20 {
				return 0, false
			}
		}
	}
	return 0, false
}

func scanLinkValue(line []byte, i int) ([]byte, int, bool) {
	if i < len(line) && line[i] == '"' {
		end, ok := scanSimpleString(line, i)
		if !ok {
			return nil, 0, false
		}
		return line[i+1 : end], end + 1, true
	}
	if bytes.HasPrefix(line[i:], []byte("null")) {
		return nil, i + 4, true
	}
	return nil, 0, false
}

func skipJSONValue(line []byte, i int) (int, bool) {
	if i >= len(line) {
		return 0, false
	}
	switch line[i] {
	case '"':
		for j := i + 1; j < len(line); j++ {
			switch line[j] {
			case '\\':
				j++
				if j >= len(line) {
					return 0, false
				}
			case '"':
				return j + 1, true
			}
		}
		return 0, false
	case '{', '[':
		depth := 0
		for j := i; j < len(line); j++ {
			switch line[j] {
			case '"':
				for j++; j < len(line); j++ {
					if line[j] == '\\' {
						j++
					} else if line[j] == '"' {
						break
					}
				}
			case '{', '[':
				depth++
			case '}', ']':
				depth--
				if depth == 0 {
					return j + 1, true
				}
			}
		}
		return 0, false
	default:
		j := i
		for j < len(line) {
			switch line[j] {
			case ' ', '\t', '\r', '\n', ',', '}', ']':
				if j == i {
					return 0, false
				}
				return j, true
			}
			j++
		}
		if j == i {
			return 0, false
		}
		return j, true
	}
}

// Borrow fields from the current scanner line. An invalid object, including
// old non-finite numbers, falls back to the storage reader's normalization.
type recordDecoder struct {
	dec jsontext.Decoder
	row RawRecord
}

// borrow returns field views valid until the next read. Stored history may
// contain escapes that jsontext rejects but ParseRecord can still read.
func (d *recordDecoder) borrow(line []byte) (RawRecord, error) {
	if d.read(line) {
		return d.row, nil
	}
	return ParseRecord(line)
}

// AppendLine consumes an owned Scan record.
func (d *HistoryDecoder) AppendLine(line json.RawMessage) error {
	row, err := d.lines.borrow(line)
	if err != nil {
		return err
	}
	// Event payloads can outlive the record. Keep small fields from
	// pinning a whole line with large, ignored extensions.
	if textField(row, "role") == "event" {
		for key, raw := range row {
			row[key] = bytes.Clone(raw)
		}
	}
	return d.Append(row)
}

func (d *recordDecoder) read(line []byte) bool {
	if d.row == nil {
		d.row = make(RawRecord)
	}
	d.dec.Reset(bytes.NewBuffer(line), jsontext.AllowDuplicateNames(true))
	if !d.object(line, d.row) {
		return false
	}
	_, err := d.dec.ReadToken()
	return err == io.EOF
}

func (d *recordDecoder) object(line []byte, row RawRecord) bool {
	clear(row)
	if t, err := d.dec.ReadToken(); err != nil || t.Kind() != '{' {
		return false
	}
	for d.dec.PeekKind() != '}' {
		key, err := d.dec.ReadToken()
		if err != nil {
			return false
		}
		name := key.String()
		value, err := d.dec.ReadValue()
		if err != nil {
			return false
		}
		// ReadValue expires on the next token. Borrow from the original line.
		end := d.dec.InputOffset()
		row[name] = line[end-int64(len(value)) : end : end]
	}
	_, err := d.dec.ReadToken()
	return err == nil
}
