package conversation

import (
	"encoding/json"
	"errors"
	"fmt"
	"iter"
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

// BranchTarget identifies a selectable point on the complete history walk.
type BranchTarget struct {
	UUID    string `json:"uuid"`
	Content string `json:"content"`
}

func (chain *Chain) BranchTargets() []BranchTarget {
	var targets []BranchTarget
	for _, node := range chain.Full() {
		if node.Message != nil && node.Message.Role == RoleUser {
			if text := node.Message.Text(); text != "" {
				targets = append(targets, BranchTarget{node.Message.UUID, truncateRunes(text, 100)})
			}
		}
	}
	return append(targets, BranchTarget{"current", "(current)"})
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
	BaseTip string
	Nodes   []Node
	Tip     string
}

func (plan HistoryPlan) Records(timestamp string) ([]RawRecord, error) {
	records := make([]RawRecord, 0, len(plan.Nodes))
	for _, node := range plan.Nodes {
		row, err := EncodeNode(node, timestamp)
		if err != nil {
			return nil, err
		}
		records = append(records, row)
	}
	return records, nil
}

// PlanAppend assigns caller-provided IDs and timestamps to ordinary messages
// and events. Each new row follows the last node in the confirmed chain.
func (chain *Chain) PlanAppend(nodes []Node, newID func() string, timestamp string) (HistoryPlan, error) {
	plan := HistoryPlan{BaseTip: chain.tip, Tip: chain.tip, Nodes: make([]Node, 0, len(nodes))}
	for _, node := range nodes {
		switch {
		case node.Message != nil && node.Event == nil:
			message := *node.Message
			if message.UUID == "" {
				message.UUID = newID()
			}
			message.ParentUUID, message.emptyParent = plan.Tip, false
			stampMessage(&message, timestamp)
			plan.Tip = message.UUID
			plan.Nodes = append(plan.Nodes, Node{Message: &message})
		case node.Event != nil && node.Message == nil:
			event := *node.Event
			payload, err := normalizeEvent(event.Type, event.Payload)
			if err != nil {
				return HistoryPlan{}, err
			}
			event.Payload = payload
			if event.UUID == "" {
				event.UUID = newID()
			}
			event.ParentUUID, event.emptyParent = plan.Tip, false
			if event.Timestamp == "" {
				event.Timestamp = timestamp
			}
			plan.Tip = event.UUID
			plan.Nodes = append(plan.Nodes, Node{Event: &event})
		default:
			return HistoryPlan{}, errors.New("append requires a message or an event")
		}
	}
	return plan, chain.Validate(plan)
}

func stampMessage(message *Message, timestamp string) {
	if message.Timestamp == "" {
		message.Timestamp = timestamp
	}
}

// Validate checks coordinates before the caller authorizes a storage append.
func (chain *Chain) Validate(plan HistoryPlan) error {
	if plan.BaseTip != chain.tip {
		return errors.New("history plan base tip changed")
	}
	seen := make(map[string]bool, len(plan.Nodes))
	tip := plan.BaseTip
	for _, node := range plan.Nodes {
		if (node.Message == nil) == (node.Event == nil) {
			return errors.New("history plan requires a message or an event")
		}
		id, parent, _ := node.links()
		if _, exists := chain.indexed[id]; id == "" || exists || seen[id] {
			return fmt.Errorf("invalid or duplicate history UUID %q", id)
		}
		if _, exists := chain.indexed[parent]; parent != "" && !exists && !seen[parent] {
			return fmt.Errorf("unknown parent UUID %q", parent)
		}
		seen[id], tip = true, id
	}
	if plan.Tip != tip {
		return errors.New("history plan tip must be its last node")
	}
	return nil
}

func (chain *Chain) Apply(plan HistoryPlan) error {
	if err := chain.Validate(plan); err != nil {
		return err
	}
	if chain.indexed == nil {
		chain.indexed = make(map[string]Node)
	}
	fast := true
	for _, node := range plan.Nodes {
		id, parent, _ := node.links()
		chain.indexed[id] = node
		if parent != chain.tip {
			fast = false
		}
		chain.tip = id
	}
	if fast {
		chain.active = append(chain.active, plan.Nodes...)
	} else {
		chain.active = chain.walk(chain.tip, false)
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
		return RewindPlan{HistoryPlan: HistoryPlan{BaseTip: chain.tip, Tip: chain.tip}}, nil
	}
	target, ok := chain.Find(targetUUID)
	if !ok || target.Message == nil {
		return RewindPlan{}, fmt.Errorf("UUID %q is not a message in history", targetUUID)
	}
	draft := target.Message.Text()
	marker := "[rewind_to_root]"
	message := Message{Role: RoleSystem, Content: &marker}
	visited := map[string]bool{targetUUID: true}
	for parent := target.Message.ParentUUID; parent != ""; {
		node, ok := chain.Find(parent)
		if !ok || visited[parent] {
			return RewindPlan{}, fmt.Errorf("cannot resolve rewind parent %q", parent)
		}
		visited[parent] = true
		if node.Message != nil {
			message = *node.Message
			break
		}
		parent = node.Event.ParentUUID
	}
	message.UUID, message.UsageBoundaryUUID, message.Timestamp = newUUID, newUUID, timestamp
	message.emptyUUID, message.emptyBoundary = false, false
	message.Usage, message.StopReason = nil, nil
	plan := HistoryPlan{BaseTip: chain.tip, Nodes: []Node{{Message: &message}}, Tip: newUUID}
	return RewindPlan{HistoryPlan: plan, Draft: &draft}, chain.Validate(plan)
}

// ForkPlan is a remapped physical log prefix, plus the draft and the referenced
// media IDs in first appearance order. The caller owns media copying.
type ForkPlan struct {
	Records  []RawRecord
	Draft    string
	MediaIDs []string
}

func PlanFork(records iter.Seq[RawRecord], target string, newID func() string) (ForkPlan, error) {
	plan := ForkPlan{Records: make([]RawRecord, 0)}
	found := target == "current"
	droppedToolIDs := make(map[string]bool)
	seenMedia := make(map[string]bool)
	for row := range records {
		role := textField(row, "role")
		if target != "current" && !absent(row["uuid"]) && textField(row, "uuid") == target {
			if role == "event" {
				return ForkPlan{}, fmt.Errorf("UUID %q belongs to an event", target)
			}
			found = true
			if node, err := DecodeNode(row); err == nil {
				plan.Draft = node.Message.Text()
			}
			break
		}
		if role == string(RoleTool) && droppedToolIDs[textField(row, "tool_call_id")] {
			continue
		}
		node, err := DecodeNode(row)
		if err != nil {
			if role == string(RoleAssistant) {
				var calls []RawRecord
				if json.Unmarshal(row["tool_calls"], &calls) == nil {
					for _, call := range calls {
						if id := textField(call, "id"); id != "" {
							droppedToolIDs[id] = true
						}
					}
				}
			}
			continue
		}
		plan.Records = append(plan.Records, canonicalRecord(row))
		if node.Message != nil {
			for _, media := range node.Message.Media {
				if !seenMedia[media.ID] {
					plan.MediaIDs = append(plan.MediaIDs, media.ID)
					seenMedia[media.ID] = true
				}
			}
		}
	}
	if !found {
		return ForkPlan{}, fmt.Errorf("UUID %q not found in history", target)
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
