package conversation

import (
	"bufio"
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	"io"
	"math"
	"slices"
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

// Restore determines the last reachable completion while the entire index is available.
func (d *HistoryDecoder) Restore() (*Chain, *TurnEnd) {
	chain := d.Chain()
	for _, node := range slices.Backward(chain.RetainedHistory()) {
		if end := node.turnEnd(); end != nil {
			return chain, end
		}
	}
	return chain, nil
}

// TryRestoreWindow recognizes a short, linear suffix rooted at a compact
// message. The prefix must prove that every ID is unique and every link
// points backwards. Otherwise the caller runs HistoryDecoder on the same file.
func TryRestoreWindow(snapshot *io.SectionReader) (*Chain, *TurnEnd, error) {
	// Bound read-ahead and avoid a second pass over large active windows.
	const tailSize = 256 << 10
	if snapshot.Size() < 4*tailSize {
		return nil, nil, nil
	}
	tail := make([]byte, tailSize)
	if _, err := snapshot.ReadAt(tail, snapshot.Size()-tailSize); err != nil {
		if err == io.EOF {
			err = io.ErrUnexpectedEOF
		}
		return nil, nil, err
	}
	marker := bytes.LastIndex(tail, []byte(`"unzip_last_uuid"`))
	if marker < 0 {
		return nil, nil, nil
	}
	start := bytes.LastIndexByte(tail[:marker], '\n')
	if start < 0 {
		return nil, nil, nil
	}
	suffix := tail[start+1:]
	nodes := compactSuffix(suffix)
	if len(nodes) == 0 {
		return nil, nil, nil
	}
	results := make(turnEnds)
	retired := make(map[string]bool)
	var decoder recordDecoder
	prefix := &io.LimitedReader{R: snapshot, N: snapshot.Size() - int64(len(suffix))}
	scanner := bufio.NewScanner(prefix)
	scanner.Buffer(nil, math.MaxInt)
	for scanner.Scan() {
		node, ok := decoder.decode(scanner.Bytes())
		if !ok || !results.add(node) {
			return nil, nil, scanner.Err()
		}
		id, _, _ := node.links()
		retired[id] = node.Message != nil
	}
	if err := scanner.Err(); err != nil {
		return nil, nil, err
	}
	if prefix.N != 0 {
		return nil, nil, io.ErrUnexpectedEOF
	}
	for _, node := range nodes {
		if !results.add(node) {
			return nil, nil, nil
		}
	}
	chain := NewChain(nodes)
	chain.retired = retired
	return chain, results[chain.tip], nil
}

// A marker inside another field or on an abandoned branch is only a hint.
func compactSuffix(suffix []byte) []Node {
	var nodes []Node
	var tip string
	for line := range bytes.SplitSeq(bytes.TrimSuffix(suffix, []byte{'\n'}), []byte{'\n'}) {
		row, err := ParseRecord(line)
		if err != nil {
			return nil
		}
		node, err := DecodeNode(row)
		id, parent, unzip := node.links()
		if err != nil || id == "" || parent != tip || (tip == "" && (node.hasParentField() || unzip == "")) {
			return nil
		}
		nodes = append(nodes, node)
		tip = id
	}
	return nodes
}

// Each unique node with a previously seen parent becomes the newest leaf.
// Inherit the last result across an absent parent, as in a full walk.
type turnEnds map[string]*TurnEnd

func (results turnEnds) add(node Node) bool {
	id, _, _ := node.links()
	parent := node.predecessor(true)
	result, known := results[parent]
	_, duplicate := results[id]
	if id == "" || duplicate || (parent != "" && !known) {
		return false
	}
	if end := node.turnEnd(); end != nil {
		result = end
	}
	results[id] = result
	return true
}

// Borrow fields from the current scanner line. An invalid object, including
// old non-finite numbers, falls back to the storage reader's normalization.
type recordDecoder struct {
	dec        jsontext.Decoder
	row, block RawRecord
}

// borrow returns field views valid until the next read. Stored history may
// contain escapes that jsontext rejects but ParseRecord can still read.
func (d *recordDecoder) borrow(line []byte) (RawRecord, error) {
	if d.read(line, false) {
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

func (d *recordDecoder) read(line []byte, project bool) bool {
	if d.row == nil {
		d.row = make(RawRecord)
	}
	d.dec.Reset(bytes.NewBuffer(line), jsontext.AllowDuplicateNames(true))
	if !d.object(line, d.row, project) {
		return false
	}
	_, err := d.dec.ReadToken()
	return err == io.EOF
}

func (d *recordDecoder) decode(line []byte) (Node, bool) {
	if !d.read(line, true) {
		return Node{}, false
	}
	// Flat message content never affects validity. Its presence on an
	// assistant is an error, and events may require a typed content field.
	if role := textField(d.row, "role"); role != "event" && role != string(RoleAssistant) {
		delete(d.row, "content")
	}
	node, err := DecodeNode(d.row)
	return node, err == nil
}

func (d *recordDecoder) object(line []byte, row RawRecord, project bool) bool {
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
		if project && name == "content_blocks" && d.dec.PeekKind() == '[' {
			if !d.blocks(line) {
				return false
			}
			row[name] = json.RawMessage(`[]`)
			continue
		}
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

// Validate every block before dropping it. Only the type of text and
// thinking strings matters here. Tool inputs still go through decodeBlock.
func (d *recordDecoder) blocks(line []byte) bool {
	if d.block == nil {
		d.block = make(RawRecord)
	}
	if _, err := d.dec.ReadToken(); err != nil {
		return false
	}
	for d.dec.PeekKind() != ']' {
		if !d.object(line, d.block, false) {
			return false
		}
		for _, key := range []string{"text", "thinking"} {
			if jsontext.Value(d.block[key]).Kind() == '"' {
				d.block[key] = json.RawMessage(`""`)
			}
		}
		if _, err := decodeBlock(d.block); err != nil {
			return false
		}
	}
	_, err := d.dec.ReadToken()
	return err == nil
}
