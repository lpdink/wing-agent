package conversation

import (
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	"io"
	"slices"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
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
		row, err := borrowHistoryRow(&validator, trimmed)
		if err != nil {
			return true
		}
		if textField(row, "uuid") != needed {
			return true
		}
		node, err := DecodeNode(row)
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
	located, err := locateWindowStart(source, onSkip)
	if err != nil || !located.found {
		return nil, nil, err
	}
	return decodeWindowRange(located, onSkip)
}

func decodeWindowRange(located locateResult, onSkip func(error)) (*Chain, *TurnEnd, error) {
	var decoder HistoryDecoder
	for i := len(located.lines) - 1; i >= 0; i-- {
		ref := located.lines[i]
		line := located.blocks[ref.block][ref.start:ref.end]
		if ref.validated {
			decoder.appendNode(ref.node)
			continue
		}
		if err := decoder.AppendLine(json.RawMessage(line)); err != nil && onSkip != nil {
			onSkip(err)
		}
	}
	chain, end := decoder.Restore()
	return chain, end, nil
}

type cachedLine struct {
	block, start, end int
	node              Node
	validated         bool
}

type locateResult struct {
	start  int64
	blocks [][]byte
	lines  []cachedLine
	found  bool
}

// locateWindowStart walks physical lines backwards, taking the nearest valid
// node and then the parent links to the active chain root. Other branches are
// passed over; unzip links never extend the model window. Matched nodes are
// decoded once and reused by the forward pass; a rejected candidate keeps its
// raw parent link so forward decoding applies the normal orphan rules.
func locateWindowStart(source WindowSource, onSkip func(error)) (locateResult, error) {
	var (
		located   locateResult
		started   bool
		needed    string
		neededRaw []byte
		decoder   recordDecoder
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
		row, err := borrowHistoryRow(&decoder, line)
		if err != nil {
			if !started && onSkip != nil {
				onSkip(err)
			}
			return true
		}
		if !started {
			node, err := DecodeNode(row)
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
			needed = parent
			neededRaw = appendRawLink(neededRaw, row["parent_uuid"])
			if needed == "" {
				neededRaw = neededRaw[:0]
			}
			return needed != ""
		}
		if !rawLinkMatches(row["uuid"], neededRaw, needed) {
			return true
		}
		node, err := DecodeNode(row)
		if err != nil {
			parent := textField(row, "parent_uuid")
			located.start, needed = lineStart, parent
			neededRaw = appendRawLink(neededRaw, row["parent_uuid"])
			if needed == "" {
				neededRaw = neededRaw[:0]
			}
			return needed != ""
		}
		id, actualParent, _ := node.links()
		if id == "" || id != needed {
			parent := textField(row, "parent_uuid")
			located.start, needed = lineStart, parent
		} else {
			located.lines[index].node, located.lines[index].validated = node, true
			located.start, needed = lineStart, actualParent
		}
		neededRaw = appendRawLink(neededRaw, row["parent_uuid"])
		if needed == "" {
			neededRaw = neededRaw[:0]
		}
		return needed != ""
	})
	if err != nil {
		return locateResult{}, err
	}
	// A chain whose root parent is absent in the file still starts at its
	// earliest matched ancestor; only absence of any valid node declines.
	return located, nil
}

func appendRawLink(dst, raw []byte) []byte {
	return append(dst[:0], bytes.TrimSpace(raw)...)
}

// rawLinkMatches compares JSON link fields directly in the common canonical
// case and decodes only escaped or empty raw views.
func rawLinkMatches(raw, neededRaw []byte, needed string) bool {
	raw = bytes.TrimSpace(raw)
	if len(raw) != 0 && bytes.Equal(raw, neededRaw) {
		return true
	}
	if len(neededRaw) != 0 && bytes.IndexByte(raw, '\\') < 0 && bytes.IndexByte(neededRaw, '\\') < 0 {
		return false
	}
	var text string
	return json.Unmarshal(raw, &text) == nil && text == needed
}

// borrowHistoryRow parses a row with the reusable decoder. Bare non-finite
// tokens are reread through storage.ReadObject's normalized view; original
// file bytes are never changed.
func borrowHistoryRow(decoder *recordDecoder, line []byte) (RawRecord, error) {
	row, err := decoder.borrow(line)
	if err == nil {
		return row, nil
	}
	if normalized := storage.ReadObject(line); normalized != nil && !bytes.Equal(normalized, line) {
		return decoder.borrow(normalized)
	}
	return nil, err
}

// HistoryLineDecoder reuses one borrowed JSON decoder across scan records.
type HistoryLineDecoder struct {
	decoder recordDecoder
}

// Identity extracts UUID and event classification without decoding payloads.
func (d *HistoryLineDecoder) Identity(line []byte) (uuid string, event bool, ok bool) {
	row, err := borrowHistoryRow(&d.decoder, line)
	if err != nil {
		return "", false, false
	}
	return textField(row, "uuid"), textField(row, "role") == "event", true
}

// Node decodes one record, reusing the same decoder on matched scans.
func (d *HistoryLineDecoder) Node(line []byte) (Node, error) {
	row, err := borrowHistoryRow(&d.decoder, line)
	if err != nil {
		return Node{}, err
	}
	return DecodeNode(row)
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
	row, err := borrowHistoryRow(&d.lines, line)
	if err != nil {
		return err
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
