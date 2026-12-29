package conversation

import (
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

// Direct callers may also address assistant, tool and textless messages.
func (chain *Chain) branchMessage(id string) (Node, error) {
	if trimSpace(id) == "" {
		return Node{}, fmt.Errorf("blank UUID: %w", ErrOutsideWindow)
	}
	node, indexed := chain.Find(id)
	wasMessage, retired := chain.retired[id]
	if !indexed && !retired {
		return Node{}, fmt.Errorf("UUID %q not found in history", id)
	}
	if node.Message == nil && !wasMessage {
		return Node{}, fmt.Errorf("UUID %q is not a message node", id)
	}
	if retired || !slices.Contains(chain.active, node) {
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
			return fmt.Errorf("invalid or duplicate history UUID %q", id)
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

func (chain *Chain) Apply(plan HistoryPlan) error {
	if err := chain.validate(plan); err != nil {
		return err
	}
	if chain.indexed == nil {
		chain.indexed = make(map[string]Node)
	}
	for _, node := range plan.nodes {
		id, _, _ := node.links()
		chain.indexed[id] = node
	}
	chain.tip = plan.tip
	if plan.replace {
		chain.active = chain.walk(chain.tip, false)
	} else {
		chain.active = append(chain.active, plan.nodes...)
	}
	return nil
}

// RewindPlan includes the target's draft. For current, Draft is nil and the
// history plan contains no rows.
type RewindPlan struct {
	HistoryPlan
	Draft *string
}

func (chain *Chain) PlanRewind(targetUUID, newUUID, timestamp string) (RewindPlan, error) {
	if targetUUID == "current" {
		return RewindPlan{HistoryPlan: HistoryPlan{baseTip: chain.tip, tip: chain.tip}}, nil
	}
	target, err := chain.branchMessage(targetUUID)
	if err != nil {
		return RewindPlan{}, err
	}
	draft := target.Message.Text()
	marker := "[rewind_to_root]"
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

func (d *HistoryDecoder) observeAssistant(row RawRecord, readable bool) {
	uuid := textField(row, "uuid")
	if readable {
		if d.readable == nil {
			d.readable = make(map[string]bool)
		}
		if uuid != "" {
			d.readable[uuid] = true
		}
		return
	}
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

func (d *HistoryDecoder) decode(row RawRecord) (Node, *rejectedCalls, error) {
	node, err := DecodeNode(row)
	role := textField(row, "role")
	if role != string(RoleTool) && role != "event" {
		d.unlinked = nil
		if role == string(RoleAssistant) {
			d.observeAssistant(row, err == nil)
		}
		return node, nil, err
	}
	group := d.byParent[textField(row, "parent_uuid")]
	if absent(row["parent_uuid"]) {
		group = d.unlinked
	}
	if group != nil && len(group.ids) > 0 {
		if uuid := textField(row, "uuid"); uuid != "" {
			d.byParent[uuid] = group
		}
		if err == nil && role == string(RoleTool) && group.ids[node.Message.ToolCallID] {
			return node, group, nil
		}
	}
	return node, nil, err
}

// A readable copy may follow the result. Decide only at the end of the selected prefix.
func (d *HistoryDecoder) orphan(group *rejectedCalls) bool {
	return group != nil && !d.readable[group.owner]
}

func (d *HistoryDecoder) Append(row RawRecord) error {
	node, group, err := d.decode(row)
	if err != nil {
		return err
	}
	if group != nil {
		if d.candidates == nil {
			d.candidates = make(map[*Message]*rejectedCalls)
		}
		d.candidates[node.Message] = group
	}
	d.nodes = append(d.nodes, node)
	return nil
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
	return NewChain(kept)
}

// PlanFork consumes a readable prefix using the same callback shape as the
// history store. A read error invalidates the whole prefix.
func (chain *Chain) PlanFork(scan func(func(json.RawMessage) bool) error, target string, newID func() string) (ForkPlan, error) {
	var plan ForkPlan
	var cut *Message
	var skip map[string]int
	if target != "current" {
		node, err := chain.branchMessage(target)
		if err != nil {
			return ForkPlan{}, err
		}
		cut = node.Message
		skip = maps.Clone(chain.shadowed)
		plan.Draft = cut.Text()
	}
	found := cut == nil
	decoder := HistoryDecoder{fork: true}
	type forkRecord struct {
		row       RawRecord
		media     []MediaRef
		candidate *rejectedCalls
	}
	var pending []forkRecord
	err := scan(func(line json.RawMessage) bool {
		row, err := ParseRecord(line)
		if err != nil {
			return true
		}
		if cut != nil {
			id := textField(row, "uuid")
			// Match the last readable occurrence, even when an older draft has identical text.
			if skip[id] > 0 {
				if _, err := DecodeNode(row); err == nil {
					skip[id]--
					return true
				}
			} else if id == target {
				if node, err := DecodeNode(row); err == nil {
					m := node.Message
					found = m != nil && m.ParentUUID == cut.ParentUUID && m.Role == cut.Role && m.Text() == plan.Draft
					return false
				}
			}
		}
		node, group, err := decoder.decode(row)
		if err != nil {
			return true
		}
		entry := forkRecord{row: canonicalRecord(row), candidate: group}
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
		return ForkPlan{}, fmt.Errorf("UUID %q not found in history", target)
	}
	pending = slices.DeleteFunc(pending, func(entry forkRecord) bool { return decoder.orphan(entry.candidate) })
	// A summary or a rewind copy may immediately follow a discarded branch.
	// Trim only the detached suffix. An ancestor can follow its child in a repaired log.
	if cut != nil && len(pending) != 0 && (cut.ParentUUID == "" || textField(pending[len(pending)-1].row, "uuid") != cut.ParentUUID) {
		ancestors := make(map[string]bool)
		for _, node := range chain.active {
			if node.Message == cut {
				break
			}
			id, _, _ := node.links()
			ancestors[id] = true
		}
		for len(pending) != 0 && !ancestors[textField(pending[len(pending)-1].row, "uuid")] {
			pending = pending[:len(pending)-1]
		}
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
	if err := remapFork(plan.Records, newID); err != nil {
		return ForkPlan{}, err
	}
	return plan, nil
}

func remapFork(records []RawRecord, newID func() string) error {
	ids := make(map[string]string, len(records))
	seen := make(map[string]bool, len(records))
	last := ""
	for _, row := range records {
		if !absent(row["uuid"]) {
			last = textField(row, "uuid")
			id := newID()
			if id == "" || seen[id] {
				return fmt.Errorf("invalid or duplicate fork UUID %q", id)
			}
			ids[last], seen[id] = id, true
		}
	}
	for _, row := range records {
		for _, key := range []string{"uuid", "parent_uuid", "unzip_last_uuid", "usage_boundary_uuid"} {
			var old string
			if absent(row[key]) || json.Unmarshal(row[key], &old) != nil {
				continue
			}
			mapped := ids[old]
			if key == "usage_boundary_uuid" && mapped == "" {
				mapped = ids[last]
			}
			setText(row, key, mapped)
		}
	}
	return nil
}
