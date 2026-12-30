package conversation

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
)

// Text returns the stored flat content or the concatenated assistant text.
func (message Message) Text() string {
	if message.Role != RoleAssistant {
		if message.Content != nil {
			return *message.Content
		}
		return ""
	}
	var text strings.Builder
	for _, block := range message.Blocks {
		if block.Type == BlockText {
			text.WriteString(block.Text)
		}
	}
	return text.String()
}

func (message Message) Reasoning() string {
	var thinking strings.Builder
	for _, block := range message.Blocks {
		if block.Type == BlockThinking && !block.Redacted {
			thinking.WriteString(block.Thinking)
		}
	}
	return thinking.String()
}

func (message Message) ToolCalls() []ToolCall {
	if message.Role != RoleAssistant {
		return message.FlatToolCalls
	}
	var calls []ToolCall
	for _, block := range message.Blocks {
		if block.Type == BlockToolUse {
			calls = append(calls, ToolCall{block.ID, block.Name, toolArguments(block.Input), block.InputError})
		}
	}
	return calls
}

// BranchTarget identifies a selectable user message in the active window or current.
type BranchTarget struct {
	UUID    string `json:"uuid"`
	Content string `json:"content"`
	Role    Role   `json:"role"`
}

func (chain *Chain) BranchTargets() []BranchTarget {
	var targets []BranchTarget
	for _, node := range chain.active {
		m := node.Message
		if m == nil || m.Role != RoleUser || m.UUID == "current" || trimSpace(m.UUID) == "" {
			continue
		}
		if text := m.Text(); text != "" {
			targets = append(targets, BranchTarget{UUID: m.UUID, Content: truncateRunes(text, 100), Role: RoleUser})
		}
	}
	return append(targets, BranchTarget{UUID: "current", Content: "(current)", Role: RoleUser})
}

var ErrOutsideWindow = errors.New("target is outside the active window; refresh branch targets")

// BranchTargetNotFoundError identifies a failed message lookup within a known session.
type BranchTargetNotFoundError struct {
	uuid  string
	event bool
}

// NewBranchTargetNotFound builds the public classification after an on-demand
// durable lookup.
func NewBranchTargetNotFound(uuid string, event bool) *BranchTargetNotFoundError {
	return &BranchTargetNotFoundError{uuid: uuid, event: event}
}

// IsEvent reports a target that resolved to a non-message node.
func (e *BranchTargetNotFoundError) IsEvent() bool { return e != nil && e.event }

func (e *BranchTargetNotFoundError) Error() string {
	if e.event {
		return fmt.Sprintf("UUID %q is not a message node", e.uuid)
	}
	return fmt.Sprintf("UUID %q not found in history", e.uuid)
}

// Direct callers may also address assistant, tool and textless messages.
func (chain *Chain) branchMessage(id string) (Node, error) {
	if trimSpace(id) == "" {
		return Node{}, fmt.Errorf("blank UUID: %w", ErrOutsideWindow)
	}
	node, indexed := chain.Find(id)
	if !indexed {
		return Node{}, &BranchTargetNotFoundError{uuid: id}
	}
	if node.Message == nil {
		return Node{}, &BranchTargetNotFoundError{uuid: id, event: true}
	}
	if !slices.Contains(chain.active, node) {
		return Node{}, fmt.Errorf("UUID %q: %w", id, ErrOutsideWindow)
	}
	return node, nil
}

func truncateRunes(text string, limit int) string {
	for offset := range text {
		if limit == 0 {
			return text[:offset]
		}
		limit--
	}
	return text
}

// HistoryPlan is one sequential append batch and the tip it installs. Values
// can be encoded before I/O. Session applies a plan only after confirmed append.
type HistoryPlan struct {
	baseTip string
	nodes   []Node
	tip     string
	replace bool
}

func (plan HistoryPlan) BaseTip() string { return plan.baseTip }

func (plan HistoryPlan) Tip() string { return plan.tip }

func (plan HistoryPlan) Records() ([]RawRecord, error) {
	records := make([]RawRecord, 0, len(plan.nodes))
	for _, node := range plan.nodes {
		row, err := EncodeNode(node, "")
		if err != nil {
			return nil, err
		}
		records = append(records, row)
	}
	return records, nil
}

// PlanAppend fills missing IDs and timestamps. A pre-stamped message keeps
// the same timestamp it carried in live events. Each row follows the confirmed tip
// or the preceding row in the batch.
func (chain *Chain) PlanAppend(nodes []Node, newID func() string, timestamp string) (HistoryPlan, error) {
	plan := HistoryPlan{baseTip: chain.tip, tip: chain.tip, nodes: make([]Node, 0, len(nodes))}
	for _, node := range nodes {
		switch {
		case node.Message != nil && node.Event == nil:
			message := *node.Message
			if message.UUID == "" {
				message.UUID = newID()
			}
			message.ParentUUID, message.emptyParent = plan.tip, false
			stampMessage(&message, timestamp)
			plan.tip = message.UUID
			plan.nodes = append(plan.nodes, Node{Message: &message})
		case node.Event != nil && node.Message == nil:
			event := *node.Event
			if event.UUID == "" {
				event.UUID = newID()
			}
			event.ParentUUID, event.emptyParent = plan.tip, false
			if event.Timestamp == "" {
				event.Timestamp = timestamp
			}
			payload := eventDefaults(event.Payload, timestamp, func() string { return requestID(newID()) })
			var err error
			event.Payload, err = normalizeEvent(event.Type, payload)
			if err != nil {
				return HistoryPlan{}, err
			}
			plan.tip = event.UUID
			plan.nodes = append(plan.nodes, Node{Event: &event})
		default:
			return HistoryPlan{}, errors.New("append requires a message or an event")
		}
	}
	return plan, chain.validate(plan)
}

func stampMessage(message *Message, timestamp string) {
	if trimSpace(message.Timestamp) == "" {
		message.Timestamp = timestamp
	}
}

// validate enforces UUID uniqueness inside the installed active window.
// Active-only cold restore intentionally drops old-prefix indexes, so a new
// UUID colliding only with a compacted prefix is not visible here (no full
// history scan is allowed on the append path).
func (chain *Chain) validate(plan HistoryPlan) error {
	if plan.baseTip != chain.tip {
		return errors.New("history plan base tip changed")
	}
	seen := make(map[string]bool, len(plan.nodes))
	tip := plan.baseTip
	for index, node := range plan.nodes {
		if (node.Message == nil) == (node.Event == nil) {
			return errors.New("history plan requires a message or an event")
		}
		id, parent, _ := node.links()
		if id == "" || chain.HasUUID(id) || seen[id] {
			return fmt.Errorf("invalid or duplicate active history UUID %q", id)
		}
		if (index != 0 || !plan.replace) && parent != tip {
			return fmt.Errorf("history node %q must follow %q", id, tip)
		}
		if node.Message != nil {
			if err := validateMessage(*node.Message); err != nil {
				return fmt.Errorf("history node %q: %w", id, err)
			}
		}
		seen[id], tip = true, id
	}
	if plan.tip != tip {
		return errors.New("history plan tip must be its last node")
	}
	return nil
}

// Install applies one committed plan. Replacements return a fresh active-only
// chain so the previous index and bodies can be collected while in-flight
// readers still hold the old snapshot. Appends extend the same chain in place.
func (chain *Chain) Install(plan HistoryPlan) (*Chain, error) {
	if err := chain.validate(plan); err != nil {
		return nil, err
	}
	if !plan.replace {
		if chain.indexed == nil {
			chain.indexed = make(map[string]Node)
		}
		for _, node := range plan.nodes {
			id, _, _ := node.links()
			chain.indexed[id] = node
		}
		chain.tip = plan.tip
		chain.active = append(chain.active, plan.nodes...)
		return chain, nil
	}
	overrides := make(map[string]Node, len(plan.nodes))
	for _, node := range plan.nodes {
		if id, _, _ := node.links(); id != "" {
			overrides[id] = node
		}
	}
	var path []Node
	seen := make(map[string]bool, len(plan.nodes)+4)
	for id := plan.tip; id != "" && !seen[id]; {
		seen[id] = true
		node, ok := overrides[id]
		if !ok {
			node, ok = chain.indexed[id]
		}
		if !ok {
			break
		}
		path = append(path, node)
		_, parent, _ := node.links()
		id = parent
	}
	slices.Reverse(path)
	return installActive(path, plan.tip, chain.shadowed), nil
}

// RewindPlan includes the target's draft. For current, Draft is nil and the
// history plan contains no rows.
type RewindPlan struct {
	HistoryPlan
	Draft *string
}

const rewindMarker = "[rewind_to_root]"

func (chain *Chain) PlanRewind(targetUUID, newUUID, timestamp string) (RewindPlan, error) {
	if targetUUID == "current" {
		return RewindPlan{HistoryPlan: HistoryPlan{baseTip: chain.tip, tip: chain.tip}}, nil
	}
	target, err := chain.branchMessage(targetUUID)
	if err != nil {
		return RewindPlan{}, err
	}
	// An active walk can stop at a missing parent or a cycle. In the latter
	// case a copied parent would lead back into the discarded suffix.
	if len(chain.active) > 0 {
		if _, cycle := chain.Find(chain.active[0].predecessor(false)); cycle {
			return RewindPlan{}, fmt.Errorf("cannot rewind a cyclic active window")
		}
	}
	draft := target.Message.Text()
	marker := rewindMarker
	message := Message{Role: RoleSystem, Content: &marker}
	visited := map[string]bool{targetUUID: true}
	for current := target; current.hasParentField(); {
		_, parent, _ := current.links()
		node, ok := chain.Find(parent)
		if !ok || visited[parent] {
			return RewindPlan{}, fmt.Errorf("cannot resolve rewind parent %q", parent)
		}
		visited[parent] = true
		if node.Message != nil {
			message = *node.Message
			break
		}
		current = node
	}
	message.UUID, message.UsageBoundaryUUID, message.Timestamp = newUUID, newUUID, timestamp
	message.emptyUUID, message.emptyBoundary = false, false
	if message.Usage != nil && message.Usage.Model != "" {
		message.ModelName = &message.Usage.Model
	}
	message.Usage, message.StopReason = nil, nil
	plan := HistoryPlan{baseTip: chain.tip, nodes: []Node{{Message: &message}}, tip: newUUID, replace: true}
	return RewindPlan{HistoryPlan: plan, Draft: &draft}, chain.validate(plan)
}

// ForkPlan is a remapped physical log prefix, plus the draft and the referenced
// media IDs in first appearance order. The caller owns media copying.
type ForkPlan struct {
	Records  []RawRecord
	Draft    string
	MediaIDs []string
	window   []int // Physical positions of the source ancestors in Records, in active order.
}

// HistoryDecoder follows rejected calls along parent links in one append-order
// scan. A call ID can be reused on another branch or in a later turn.
type HistoryDecoder struct {
	lines      recordDecoder
	nodes      []Node
	readable   map[string]bool
	byParent   map[string]*rejectedCalls
	candidates map[*Message]*rejectedCalls
	fork       bool
	unlinked   *rejectedCalls
}

type rejectedCalls struct {
	owner string
	ids   map[string]bool
}

func rejectedCallIDs(row RawRecord, field string) map[string]bool {
	ids := make(map[string]bool)
	var calls []json.RawMessage
	if json.Unmarshal(row[field], &calls) != nil {
		return ids
	}
	for _, call := range calls {
		var fields RawRecord
		if json.Unmarshal(call, &fields) != nil ||
			(field == "content_blocks" && textField(fields, "type") != string(BlockToolUse)) {
			continue
		}
		if id := textField(fields, "id"); id != "" {
			ids[id] = true
		}
	}
	return ids
}

func (d *HistoryDecoder) markReadable(uuid string) {
	if d.readable == nil {
		d.readable = make(map[string]bool)
	}
	if uuid != "" {
		d.readable[uuid] = true
	}
}

func (d *HistoryDecoder) observeRejectedAssistant(row RawRecord) {
	uuid := textField(row, "uuid")
	if d.byParent == nil {
		d.byParent = make(map[string]*rejectedCalls)
	}
	flat := rejectedCallIDs(row, "tool_calls")
	if d.fork && len(flat) > 0 {
		// Only forks infer ownership for adjacent results without a parent.
		// Keep the owner so a readable copy can still rescue the result.
		d.unlinked = &rejectedCalls{owner: uuid, ids: flat}
	}
	if _, seen := d.byParent[uuid]; uuid != "" && !seen {
		ids := rejectedCallIDs(row, "content_blocks")
		maps.Copy(ids, flat)
		d.byParent[uuid] = &rejectedCalls{owner: uuid, ids: ids}
	}
}

// observeLinked propagates rejected assistant calls through tool and event
// rows. It is the single pairing rule for raw and already-decoded rows.
func (d *HistoryDecoder) observeLinked(role, uuid, parent string, hasParent bool, toolCallID string, candidate bool) *rejectedCalls {
	group := d.byParent[parent]
	if !hasParent {
		group = d.unlinked
	}
	if group != nil && len(group.ids) > 0 {
		if uuid != "" {
			d.byParent[uuid] = group
		}
		if candidate && role == string(RoleTool) && group.ids[toolCallID] {
			return group
		}
	}
	return nil
}

// observeNode is the shared call-pairing entry for decoded nodes.
func (d *HistoryDecoder) observeNode(node Node) *rejectedCalls {
	if node.Event != nil {
		return d.observeLinked("event", node.Event.UUID, node.Event.ParentUUID, node.hasParentField(), "", false)
	}
	message := node.Message
	if message == nil {
		return nil
	}
	role := string(message.Role)
	if role != string(RoleTool) && role != "event" {
		d.unlinked = nil
		if role == string(RoleAssistant) {
			d.markReadable(message.UUID)
		}
		return nil
	}
	return d.observeLinked(role, message.UUID, message.ParentUUID, node.hasParentField(), message.ToolCallID, role == string(RoleTool))
}

// observeCalls handles unreadable rows during fork scans, where no decoded
// node exists but rejected call IDs still propagate through parent links.
func (d *HistoryDecoder) observeCalls(row RawRecord, node Node) *rejectedCalls {
	if node.Message != nil || node.Event != nil {
		return d.observeNode(node)
	}
	role := textField(row, "role")
	if role != string(RoleTool) && role != "event" {
		d.unlinked = nil
		if role == string(RoleAssistant) {
			d.observeRejectedAssistant(row)
		}
		return nil
	}
	return d.observeLinked(role, textField(row, "uuid"), textField(row, "parent_uuid"), !absent(row["parent_uuid"]), "", false)
}

// A readable copy may follow the result. Decide only at the end of the selected prefix.
func (d *HistoryDecoder) orphan(group *rejectedCalls) bool {
	return group != nil && !d.readable[group.owner]
}

func (d *HistoryDecoder) Append(row RawRecord) error {
	node, err := DecodeNode(row)
	if err != nil {
		d.observeCalls(row, Node{})
		return err
	}
	d.appendNode(node)
	return nil
}

// appendNode is the shared business handling point for decoded nodes from
// normal appends, fork scans and the pre-decoded active-window path.
func (d *HistoryDecoder) appendNode(node Node) {
	if node.Event != nil {
		event := *node.Event
		payload := make(RawRecord, len(event.Payload))
		for key, raw := range event.Payload {
			payload[key] = bytes.Clone(raw)
		}
		event.Payload = payload
		node.Event = &event
	}
	group := d.observeNode(node)
	if group != nil && node.Message != nil {
		if d.candidates == nil {
			d.candidates = make(map[*Message]*rejectedCalls)
		}
		d.candidates[node.Message] = group
	}
	if node.Message != nil || node.Event != nil {
		d.nodes = append(d.nodes, node)
	}
}

func (d *HistoryDecoder) Chain() *Chain {
	if len(d.candidates) == 0 {
		return NewChain(d.nodes)
	}
	kept := make([]Node, 0, len(d.nodes))
	for _, node := range d.nodes {
		if !d.orphan(d.candidates[node.Message]) {
			kept = append(kept, node)
		}
	}
	chain := NewChain(kept)
	// Fork scans stop at the selected occurrence, before orphan filtering.
	// Only results before the winner count, even if more follow it.
	dropped := make(map[string]int)
	for _, node := range d.nodes {
		id, _, _ := node.links()
		if d.orphan(d.candidates[node.Message]) {
			dropped[id]++
		} else if n := dropped[id]; n != 0 && node == chain.indexed[id] {
			chain.countEarlier(id, n)
		}
	}
	return chain
}

type forkRecord struct {
	row        RawRecord
	id, parent string
	media      []MediaRef
	candidate  *rejectedCalls
	shadowed   bool
}

// PlanFork consumes a readable prefix using the same callback shape as the
// history store. A read error invalidates the whole prefix.
func (chain *Chain) PlanFork(scan func(func(json.RawMessage) bool) error, target string, newID func() string) (ForkPlan, error) {
	var plan ForkPlan
	var cut *Message
	window := chain.active
	if target != "current" {
		node, err := chain.branchMessage(target)
		if err != nil {
			return ForkPlan{}, err
		}
		cut = node.Message
		window = window[:slices.Index(window, node)]
		plan.Draft = cut.Text()
	}
	found := cut == nil
	root := cut != nil && len(window) == 0
	skip := maps.Clone(chain.shadowed)
	decoder := HistoryDecoder{fork: true}
	var pending []forkRecord
	parse := ParseRecord
	if root {
		parse = decoder.lines.borrow
	}
	err := scan(func(line json.RawMessage) bool {
		row, err := parse(line)
		if err != nil {
			return true
		}
		// At the window root only the cut needs verification. Nothing before
		// it can be inherited, including media on old branches.
		if root && textField(row, "uuid") != target {
			return true
		}
		node, err := DecodeNode(row)
		id, parent, _ := node.links()
		shadowed := skip[id] > 0
		if shadowed {
			skip[id]--
		} else if cut != nil && id == target {
			m := node.Message
			if m != nil && parent == cut.ParentUUID && m.Role == cut.Role && m.Text() == plan.Draft {
				found = true
				return false
			}
			// An earlier discarded copy with the same UUID is not the active
			// cut. Skip it instead of stopping the scan.
			if m != nil && m.Role != RoleTool {
				decoder.unlinked = nil
			}
			return true
		}
		// A skipped assistant cannot rescue a tool result. A skipped tool
		// or event can still propagate the rejection to later descendants.
		omit := cut != nil && shadowed
		if omit && node.Message != nil && node.Message.Role != RoleTool {
			decoder.unlinked = nil
			return true
		}
		group := decoder.observeCalls(row, node)
		if err != nil || omit {
			return true
		}
		entry := forkRecord{row: canonicalRecord(row), id: id, parent: parent, candidate: group, shadowed: shadowed}
		if node.Message != nil {
			entry.media = node.Message.Media
		}
		pending = append(pending, entry)
		return true
	})
	if err != nil {
		return ForkPlan{}, err
	}
	if !found {
		return ForkPlan{}, &BranchTargetNotFoundError{uuid: target}
	}
	pending, plan.window, err = decoder.forkPrefix(pending, window, cut == nil)
	if err != nil {
		return ForkPlan{}, err
	}
	seenMedia := make(map[string]bool)
	plan.Records = make([]RawRecord, 0, len(pending))
	for _, entry := range pending {
		plan.Records = append(plan.Records, entry.row)
		for _, ref := range entry.media {
			if !seenMedia[ref.ID] {
				plan.MediaIDs = append(plan.MediaIDs, ref.ID)
				seenMedia[ref.ID] = true
			}
		}
	}
	if m := chain.cutToolReminder(target); m != nil {
		parent := textField(plan.Records[plan.window[len(plan.window)-1]], "uuid")
		m.ParentUUID = parent
		row, err := EncodeNode(Node{Message: m}, m.Timestamp)
		if err != nil {
			return ForkPlan{}, err
		}
		plan.window = append(plan.window, len(plan.Records))
		plan.Records = append(plan.Records, row)
	}
	if err := plan.remapFork(newID); err != nil {
		return ForkPlan{}, err
	}
	return plan, nil
}

func (d *HistoryDecoder) forkPrefix(records []forkRecord, window []Node, current bool) ([]forkRecord, []int, error) {
	// Map source ancestors to their winning physical occurrences. Checking
	// UUIDs alone would also accept an older copy after tool filtering.
	wanted := make(map[string]int, len(window))
	for i, node := range window {
		id, _, _ := node.links()
		wanted[id] = i
	}
	positions := make([]int, len(window))
	for i := range positions {
		positions[i] = -1
	}
	for i, row := range records {
		if at, ok := wanted[row.id]; ok && !row.shadowed && positions[at] < 0 {
			positions[at] = i
		}
	}
	last := -1
	var tip string
	for i, pos := range positions {
		if pos < 0 || d.orphan(records[pos].candidate) {
			// A repaired assistant after the cut cannot rescue a result within
			// it. Only a contiguous prefix of the same window can survive.
			if current || i == 0 {
				return nil, nil, fmt.Errorf("missing fork ancestor: %w", ErrOutsideWindow)
			}
			positions = positions[:i]
			break
		}
		last, tip = pos, records[pos].id
	}
	kept := records[:0]
	for i, row := range records {
		if d.orphan(row.candidate) {
			continue
		}
		// An ancestor can occur physically after the desired tip. A detached
		// child referencing that tip would prevent it from being a leaf.
		if at, ok := wanted[row.id]; ok && at < len(positions) && positions[at] == i {
			positions[at] = len(kept)
		} else if !current && (i > last || row.parent == tip) {
			continue
		}
		kept = append(kept, row)
	}
	return kept, positions, nil
}

// Child verifies the actual encoded records with the same leaf selection as
// cold recovery. Do this before staging a directory or publishing a session.
func (plan ForkPlan) Child(nodes []Node) (*Chain, error) {
	full := NewChain(nodes)
	if len(nodes) != len(plan.Records) || !slices.EqualFunc(plan.window, full.active, func(index int, node Node) bool {
		return index < len(nodes) && nodes[index] == node
	}) {
		return nil, fmt.Errorf("fork would select another branch: %w", ErrOutsideWindow)
	}
	return activeChainFrom(full), nil
}

func (plan *ForkPlan) remapFork(newID func() string) error {
	ids := make(map[string]string, len(plan.Records))
	seen := make(map[string]bool, len(plan.Records))
	for _, row := range plan.Records {
		if old := textField(row, "uuid"); old != "" {
			id := newID()
			if id == "" || seen[id] {
				return fmt.Errorf("invalid or duplicate fork UUID %q", id)
			}
			ids[old], seen[id] = id, true
		}
	}
	var tip string
	if len(plan.window) != 0 {
		last := plan.window[len(plan.window)-1]
		tip = ids[textField(plan.Records[last], "uuid")]
	}
	for _, row := range plan.Records {
		for _, key := range []string{"uuid", "parent_uuid", "unzip_last_uuid", "usage_boundary_uuid"} {
			var old string
			if absent(row[key]) || json.Unmarshal(row[key], &old) != nil || (old == "" && key != "usage_boundary_uuid") {
				continue
			}
			mapped := ids[old]
			if key == "usage_boundary_uuid" && mapped == "" {
				mapped = tip
			}
			setText(row, key, mapped)
		}
	}
	return nil
}
