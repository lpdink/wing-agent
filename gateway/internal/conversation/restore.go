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

// Restore builds the active-only chain after a full streaming decode. The
// reachable completion is computed before trimming summary links so callers
// do not decode the same stream a second time.
func (d *HistoryDecoder) Restore() (*Chain, *TurnEnd) {
	full := d.Chain()
	end := full.TurnEnd()
	return activeChainFrom(full), end
}

// RetainedTurnEndWindow follows summary links from the installed active chain
// through the fixed snapshot in one backward Reverse pass until the first
// reachable completion. It never scans past a missing parent.
func RetainedTurnEndWindow(source WindowSource, chain *Chain) (*TurnEnd, error) {
	if source.Size() == 0 || chain == nil || len(chain.active) == 0 {
		return nil, nil
	}
	seen := make(map[string]bool, len(chain.active))
	for _, node := range chain.active {
		if id, _, _ := node.links(); id != "" {
			seen[id] = true
		}
	}
	needed := chain.active[0].predecessor(true)
	if needed == "" || seen[needed] {
		return nil, nil
	}
	var validator recordDecoder
	var result *TurnEnd
	err := source.Reverse(func(line []byte, _ int64) bool {
		trimmed := bytes.TrimSpace(line)
		if len(trimmed) == 0 {
			return true
		}
		uuid, _, ok := fastLinks(trimmed)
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
		}
		if !bytes.Equal(uuid, []byte(needed)) {
			return true
		}
		node, err := decodeValidatedLine(&validator, trimmed)
		if err != nil {
			return false
		}
		id, _, _ := node.links()
		if id == "" || seen[id] {
			return false
		}
		seen[id] = true
		if end := node.turnEnd(); end != nil {
			result = end
			return false
		}
		next := node.predecessor(true)
		if next == "" || seen[next] {
			return false
		}
		needed = next
		return true
	})
	if err != nil {
		return nil, err
	}
	return result, nil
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
	return RestoreWindowLogged(source, nil)
}

// RestoreWindowLogged is RestoreWindow with a callback for records skipped by
// the decoder, preserving the debug visibility of the old forward scan.
func RestoreWindowLogged(source WindowSource, onSkip func(error)) (*Chain, *TurnEnd, error) {
	if source.Size() == 0 {
		return installActive(nil, "", nil), nil, nil
	}
	var ignored map[int64]bool
	for {
		located, err := locateWindowStart(source, ignored, onSkip)
		if err != nil || !located.found {
			return nil, nil, err
		}
		chain, end, err := decodeWindowRange(source, located, onSkip)
		if err != nil {
			return nil, nil, err
		}
		// A rejected matched parent can disconnect an otherwise valid suffix.
		// If forward decoding drops the suffix too, retry past that boundary.
		if located.rejected && len(chain.Active()) == 0 {
			if ignored == nil {
				ignored = make(map[int64]bool)
			}
			ignored[located.rejectedAt] = true
			continue
		}
		return chain, end, nil
	}
}

func decodeWindowRange(source WindowSource, located locateResult, onSkip func(error)) (*Chain, *TurnEnd, error) {
	var decoder HistoryDecoder
	for i := len(located.lines) - 1; i >= 0; i-- {
		ref := located.lines[i]
		line := located.blocks[ref.block][ref.start:ref.end]
		if ref.validated {
			decoder.appendValidated(ref.node)
			continue
		}
		if err := decoder.AppendLine(json.RawMessage(line)); err != nil {
			if onSkip != nil {
				onSkip(err)
			}
			if !validStoredLine(line) {
				// storage.ReadObject replaces bare NaN/Infinity/-Infinity with
				// null in the read view (storage/history_json.go; see
				// storage/testdata/python_history.jsonl in
				// TestColdPythonStorageFixture). Reread only when raw bytes are
				// not valid JSON; the original file remains unchanged.
				var fallback HistoryDecoder
				if err := source.ScanFrom(located.start, func(line json.RawMessage) bool {
					if err := fallback.AppendLine(line); err != nil && onSkip != nil {
						onSkip(err)
					}
					return true
				}); err != nil {
					return nil, nil, err
				}
				chain, end := fallback.Restore()
				return chain, end, nil
			}
		}
	}
	chain, end := decoder.Restore()
	return chain, end, nil
}

func validStoredLine(line []byte) bool {
	return len(line) != 0 && line[0] == '{' && utf8.Valid(line) && json.Valid(line)
}

type cachedLine struct {
	block, start, end int
	node              Node
	validated         bool
}

type locateResult struct {
	start      int64
	blocks     [][]byte
	lines      []cachedLine
	found      bool
	rejected   bool
	rejectedAt int64
}

// locateWindowStart walks physical lines backwards, taking the nearest valid
// node and then the parent links to the active chain root. Other branches are
// passed over; unzip links never extend the model window. Matched candidates
// are validated while cached so a decoder-rejected row becomes a boundary
// rather than forcing the whole old prefix into the range.
func locateWindowStart(source WindowSource, ignored map[int64]bool, onSkip func(error)) (locateResult, error) {
	var (
		located   locateResult
		started   bool
		needed    []byte
		neededAt  []byte
		validator recordDecoder
	)
	appendLine := func(data []byte) {
		const blockSize = 64 << 10
		last := len(located.blocks) - 1
		if last < 0 || cap(located.blocks[last])-len(located.blocks[last]) < len(data) {
			size := blockSize
			if len(data) > size {
				size = len(data)
			}
			located.blocks = append(located.blocks, make([]byte, 0, size))
			last = len(located.blocks) - 1
		}
		begin := len(located.blocks[last])
		located.blocks[last] = append(located.blocks[last], data...)
		located.lines = append(located.lines, cachedLine{block: last, start: begin, end: len(located.blocks[last])})
	}
	err := source.Reverse(func(line []byte, lineStart int64) bool {
		trimmed := bytes.TrimSpace(line)
		if len(trimmed) == 0 {
			return true
		}
		appendLine(trimmed)
		index := len(located.lines) - 1
		ref := located.lines[index]
		line = located.blocks[ref.block][ref.start:ref.end]
		if !started {
			node, err := decodeValidatedLine(&validator, line)
			if err != nil {
				if onSkip != nil {
					onSkip(err)
				}
				return true
			}
			id, parent, _ := node.links()
			if id == "" {
				return true
			}
			located.lines[index].node, located.lines[index].validated = node, true
			started, located.start, located.found = true, lineStart, true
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
		node, err := decodeValidatedLine(&validator, line)
		if err != nil {
			if onSkip != nil {
				onSkip(err)
			}
			// Non-canonical rows belong to storage normalization; keep the raw
			// parent so the fallback forward scan can decide their readability.
			if !validStoredLine(trimmed) || ignored[lineStart] {
				located.start = lineStart
				neededAt = append(neededAt[:0], parent...)
				needed = neededAt
				return len(needed) != 0
			}
			// A later readable occurrence with the same UUID wins in the
			// forward chain. Skip this rejected duplicate and follow the
			// winning node's parent instead of treating the rejection as a
			// boundary.
			if found, dupNode, ok := findLaterValidDuplicate(located.lines[:index], located.blocks, string(needed), &validator); ok {
				located.lines[found].node, located.lines[found].validated = dupNode, true
				_, dupParent, _ := dupNode.links()
				located.start = lineStart
				neededAt = append(neededAt[:0], dupParent...)
				needed = neededAt
				return len(needed) != 0
			}
			located.start, located.rejected, located.rejectedAt = lineStart, true, lineStart
			return false
		}
		id, actualParent, _ := node.links()
		if id == "" || !bytes.Equal([]byte(id), needed) {
			located.start = lineStart
			neededAt = append(neededAt[:0], parent...)
			needed = neededAt
			return len(needed) != 0
		}
		located.lines[index].node, located.lines[index].validated = node, true
		located.start = lineStart
		neededAt = append(neededAt[:0], actualParent...)
		needed = neededAt
		return len(needed) != 0
	})
	if err != nil {
		return locateResult{}, err
	}
	// A chain whose root parent is absent in the file still starts at its
	// earliest matched ancestor; only absence of any valid node declines.
	return located, nil
}

func findLaterValidDuplicate(lines []cachedLine, blocks [][]byte, uuid string, validator *recordDecoder) (int, Node, bool) {
	for i, ref := range lines {
		line := blocks[ref.block][ref.start:ref.end]
		rawUUID, _, ok := fastLinks(line)
		if !ok {
			row, err := ParseRecord(line)
			if err != nil {
				continue
			}
			var text string
			if json.Unmarshal(row["uuid"], &text) != nil {
				continue
			}
			rawUUID = []byte(text)
		}
		if string(rawUUID) != uuid {
			continue
		}
		if ref.validated {
			if id, _, _ := ref.node.links(); id == uuid {
				return i, ref.node, true
			}
			continue
		}
		node, err := decodeValidatedLine(validator, line)
		if err != nil {
			continue
		}
		if id, _, _ := node.links(); id == uuid {
			return i, node, true
		}
	}
	return 0, Node{}, false
}

func decodeValidatedLine(decoder *recordDecoder, line []byte) (Node, error) {
	row, err := decoder.borrow(line)
	if err != nil {
		return Node{}, err
	}
	return DecodeNode(row)
}

// DecodeHistoryLine reads one scan record for tail, target and pending checks.
func DecodeHistoryLine(line json.RawMessage) (Node, bool) {
	var decoder recordDecoder
	node, err := decodeValidatedLine(&decoder, line)
	return node, err == nil
}

// DecodeHistoryIdentity extracts a record's UUID and event classification
// without decoding large content or usage payloads. Unreadable JSON declines;
// callers decode the full record only when an identity matches.
func DecodeHistoryIdentity(line json.RawMessage) (uuid string, event bool, ok bool) {
	trimmed := bytes.TrimSpace(line)
	if len(trimmed) == 0 {
		return "", false, false
	}
	rawUUID, role, ok := fastIdentity(trimmed)
	if !ok {
		row, err := ParseRecord(trimmed)
		if err != nil {
			return "", false, false
		}
		return textField(row, "uuid"), textField(row, "role") == "event", true
	}
	return string(rawUUID), bytes.Equal(role, []byte("event")), true
}

// fastLinks extracts top-level uuid and parent_uuid without decoding values.
// Escapes, duplicate oddities or other non-canonical JSON decline to ParseRecord.
func fastLinks(line []byte) (uuid, parent []byte, ok bool) {
	uuid, parent, _, ok = fastTopFields(line)
	return uuid, parent, ok
}

func fastIdentity(line []byte) (uuid, role []byte, ok bool) {
	uuid, _, role, ok = fastTopFields(line)
	return uuid, role, ok
}

// fastTopFields scans top-level UUID, parent and role values in one pass.
func fastTopFields(line []byte) (uuid, parent, role []byte, ok bool) {
	i := skipSpace(line, 0)
	if i >= len(line) || line[i] != '{' {
		return nil, nil, nil, false
	}
	i = skipSpace(line, i+1)
	if i < len(line) && line[i] == '}' {
		i = skipSpace(line, i+1)
		return nil, nil, nil, i == len(line)
	}
	for {
		if i < 0 || i >= len(line) || line[i] != '"' {
			return nil, nil, nil, false
		}
		keyEnd, valid := scanSimpleString(line, i)
		if !valid {
			return nil, nil, nil, false
		}
		key := line[i+1 : keyEnd]
		i = skipSpace(line, keyEnd+1)
		if i >= len(line) || line[i] != ':' {
			return nil, nil, nil, false
		}
		i = skipSpace(line, i+1)
		switch {
		case bytes.Equal(key, []byte("uuid")):
			value, next, valid := scanLinkValue(line, i)
			if !valid {
				return nil, nil, nil, false
			}
			uuid, i = value, next
		case bytes.Equal(key, []byte("parent_uuid")):
			value, next, valid := scanLinkValue(line, i)
			if !valid {
				return nil, nil, nil, false
			}
			parent, i = value, next
		case bytes.Equal(key, []byte("role")):
			value, next, valid := scanLinkValue(line, i)
			if !valid {
				return nil, nil, nil, false
			}
			role, i = value, next
		default:
			next, valid := skipJSONValue(line, i)
			if !valid {
				return nil, nil, nil, false
			}
			i = next
		}
		i = skipSpace(line, i)
		if i >= len(line) {
			return nil, nil, nil, false
		}
		switch line[i] {
		case ',':
			i = skipSpace(line, i+1)
		case '}':
			i = skipSpace(line, i+1)
			return uuid, parent, role, i == len(line)
		default:
			return nil, nil, nil, false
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
		for j := i + 1; j < len(line); {
			offset := bytes.IndexByte(line[j:], '"')
			if offset < 0 {
				return 0, false
			}
			quote := j + offset
			slashes := 0
			for k := quote - 1; k > i && line[k] == '\\'; k-- {
				slashes++
			}
			if slashes%2 == 0 {
				return quote + 1, true
			}
			j = quote + 1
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

// Borrow fields from the current scanner line. A non-canonical object falls
// back to ParseRecord, and storage.ReadObject owns the non-finite read view
// described in history_json.go while keeping original file bytes intact.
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
