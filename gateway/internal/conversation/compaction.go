package conversation

import (
	"bytes"
	"encoding/json"
	"errors"
	"regexp"
	"slices"
	"strings"

	"github.com/google/uuid"
)

const (
	CompactPrefix        = "[Compact]"
	SystemReminderPrefix = "[System Reminder]"
	ImageMessage         = "[image message]"
	PendingCompactKey    = "pending_compact"
)

var (
	ErrCompactionAborted   = errors.New("session chain changed during compaction; retry")
	ErrCompactionDiscarded = errors.New("pending compaction was discarded")
)

type CompactLimits struct {
	WindowTokens     int64
	KeepRecentTokens int64
}

func (limits CompactLimits) Validate() error {
	if limits.KeepRecentTokens < 0 || limits.WindowTokens <= limits.KeepRecentTokens {
		return errors.New("context_window_tokens must > keep_recent_tokens >= 0")
	}
	return nil
}

// PendingCompact is the recoverable result of one background call.
type PendingCompact struct {
	CompactContent string `json:"compact_content"`
	StartUUID      string `json:"start_uuid"`
	EndUUID        string `json:"end_uuid"`
	Usage          *Usage `json:"usage"`
	Timestamp      string `json:"timestamp"`
}

func (p PendingCompact) NodeID() string {
	return uuid.NewSHA1(uuid.NameSpaceOID, []byte("wing.compact/"+p.StartUUID+"/"+p.EndUUID+"/"+p.Timestamp)).String()
}

func DecodePendingCompact(data []byte) (PendingCompact, error) {
	raw, err := ParseRecord(data)
	if err != nil {
		return PendingCompact{}, err
	}
	if textField(raw, "discarded") != "" {
		return PendingCompact{}, ErrCompactionDiscarded
	}
	for _, required := range []string{"compact_content", "start_uuid", "end_uuid"} {
		if absent(raw[required]) {
			return PendingCompact{}, errors.New("pending compaction missing " + required)
		}
	}
	var pending PendingCompact
	fields := withoutFields(raw, "usage")
	body, err := json.Marshal(fields)
	if err != nil {
		return PendingCompact{}, err
	}
	if err := json.Unmarshal(body, &pending); err != nil {
		return PendingCompact{}, err
	}
	if !bytes.Equal(bytes.TrimSpace(raw["usage"]), []byte("{}")) {
		pending.Usage, err = decodeUsage(raw["usage"])
	}
	return pending, err
}

func EncodePendingCompact(pending PendingCompact) ([]byte, error) {
	type diskUsage struct {
		usageRecord
		StopReason *string `json:"stop_reason"`
	}
	var usage *diskUsage
	if record := encodeUsage(pending.Usage); record != nil {
		usage = &diskUsage{usageRecord: *record, StopReason: record.StopReason}
	}
	return json.Marshal(struct {
		PendingCompact
		Usage *diskUsage `json:"usage"`
	}{pending, usage})
}

type CompactDecision struct {
	// DiscardPending also applies when a fresh Start is returned.
	DiscardPending bool
	// ApplyPending means caller can ask PlanPendingCompact for the write.
	ApplyPending bool
	Start        *CompactWork
}

// DecideCompaction governs main-call preparation. For an input append, pass
// next, and use only the pending decisions. Running means a background task
// is still in flight. A nil limits pointer means compaction is disabled.
func (chain *Chain) DecideCompaction(limits *CompactLimits, pending *PendingCompact, running bool, next *Message) CompactDecision {
	var decision CompactDecision
	if pending != nil {
		if !chain.HasUUID(pending.NodeID()) && chain.pendingEnd(*pending) >= 0 {
			decision.ApplyPending = limits != nil && chain.contextStats(next).Tokens >= limits.WindowTokens
			return decision
		}
		decision.DiscardPending = true
		running = false
	}
	if limits == nil || running || next != nil {
		return decision
	}
	stats := chain.ContextStats()
	if stats.Tokens < limits.WindowTokens-limits.KeepRecentTokens {
		return decision
	}
	cut := stats.MessageCount
	if stats.Anchor != nil {
		cut = stats.Anchor.MessageIndex
	} else {
		for _, node := range slices.Backward(chain.active) {
			if node.Message != nil {
				if node.Message.Role == RoleUser {
					cut--
				}
				break
			}
		}
	}
	if cut > 0 {
		decision.Start = &CompactWork{interval: chain.Window()[:cut]}
	}
	return decision
}

// CanApplyPending reports whether both pending endpoints remain selectable in
// the active window.
func (chain *Chain) CanApplyPending(pending PendingCompact) bool {
	return chain.pendingEnd(pending) >= 0
}

// pendingEnd returns the end position in the message window.
func (chain *Chain) pendingEnd(pending PendingCompact) int {
	start, end, index := -1, -1, 0
	for _, node := range chain.active {
		message := node.Message
		if message == nil {
			continue
		}
		if message.UUID == pending.StartUUID {
			start = index
		}
		if message.UUID == pending.EndUUID {
			end = index
		}
		index++
	}
	if start < 0 || start > end {
		return -1
	}
	return end
}

// CompactWork captures the measured messages at launch. All nested values in
// the request are read-only. Provider options and declaration snapshots are
// supplied by Session for both the main and compaction calls.
type CompactWork struct {
	interval []Message
}

func (chain *Chain) PlanManualCompact() CompactWork {
	return CompactWork{interval: chain.Window()}
}

func (work CompactWork) Request(system Message, instruction string) []Message {
	messages := make([]Message, 0, len(work.interval)+2)
	messages = append(messages, summaryMessage(system))
	for _, message := range work.interval {
		messages = append(messages, summaryMessage(message))
	}
	prompt := compactPromptToolBan + compactPromptBody
	if instruction = trimSpace(instruction); instruction != "" {
		prompt += "\n\n    ## Additional instruction from the user (highest priority for summary content):\n    " + instruction
	}
	prompt += compactPromptFormat
	return append(messages, Message{Role: RoleUser, Content: &prompt})
}

func summaryMessage(message Message) Message {
	if len(message.Media) == 0 {
		return message
	}
	if message.Text() != "" {
		message.summaryOmittedMedia = true
		message.Media = nil
		return message
	}
	marker := ImageMessage
	return Message{
		Role: message.Role, Content: &marker, ToolCallID: message.ToolCallID, OriginSessionID: message.OriginSessionID,
		ToolSuccess: message.ToolSuccess, summaryOmittedMedia: true,
		Sender: message.Sender, emptyToolCall: message.emptyToolCall, emptyOrigin: message.emptyOrigin,
	}
}

var (
	compactTag      = regexp.MustCompile(`</?(?:summary|last-user-message|read-files|modified-files)(?:\s[^<>]*)?/?>`)
	plainCompactTag = regexp.MustCompile(`</?(?:summary|last-user-message|read-files|modified-files)>`)
)

func compactSummary(response string) (string, string) {
	header, tail, found := strings.Cut(trimSpace(response), "<summary>")
	body, footer, closed := strings.Cut(tail, "</summary>")
	if !found || !closed {
		return "", "missing_tags"
	}
	summary := trimSpace(plainCompactTag.ReplaceAllString(body, ""))
	switch {
	case summary == "":
		return summary, "empty_summary"
	case header != "" || footer != "" || compactTag.MatchString(body):
		return summary, "noncanonical"
	default:
		return summary, "valid"
	}
}

// CompactOutputFormat describes the final provider response independently of commit.
func CompactOutputFormat(response string, toolAttempted bool) string {
	_, format := compactSummary(response)
	if toolAttempted && (format == "valid" || format == "noncanonical") {
		return "tool_attempted"
	}
	return format
}

func (work CompactWork) Render(response string) (string, error) {
	summary, format := compactSummary(response)
	if format == "missing_tags" {
		return "", errors.New("can't extract summary")
	}
	return renderCompactNode(work.interval, summary), nil
}

func (work CompactWork) Pending(response string, usage *Usage, timestamp string) (PendingCompact, error) {
	if len(work.interval) == 0 {
		return PendingCompact{}, errors.New("compaction interval is empty")
	}
	content, err := work.Render(response)
	if err != nil {
		return PendingCompact{}, err
	}
	return PendingCompact{content, work.interval[0].UUID, work.interval[len(work.interval)-1].UUID, usage, timestamp}, nil
}

func (chain *Chain) PlanManualCommit(work CompactWork, content, newUUID, timestamp string) (HistoryPlan, error) {
	window := chain.Window()
	if !slices.EqualFunc(work.interval, window, func(before, after Message) bool { return before.UUID == after.UUID }) {
		return HistoryPlan{}, ErrCompactionAborted
	}
	end := ""
	if len(window) > 0 {
		end = window[len(window)-1].UUID
	}
	root := Message{UUID: newUUID, Role: RoleUser, Sender: SenderCompaction, Timestamp: timestamp, Content: &content, UnzipLastUUID: end, UsageBoundaryUUID: newUUID}
	plan := HistoryPlan{baseTip: chain.tip, nodes: []Node{{Message: &root}}, tip: newUUID, replace: true}
	return plan, chain.validate(plan)
}

func (chain *Chain) PlanPendingCompact(pending PendingCompact, next *Message, newID func() string, timestamp string) (HistoryPlan, error) {
	end := chain.pendingEnd(pending)
	if end < 0 {
		return HistoryPlan{}, ErrCompactionAborted
	}
	window := chain.Window()
	root := Message{UUID: pending.NodeID(), Role: RoleUser, Sender: SenderCompaction, Timestamp: timestamp, Content: &pending.CompactContent, UnzipLastUUID: pending.EndUUID}
	plan := HistoryPlan{baseTip: chain.tip, nodes: []Node{{Message: &root}}, tip: root.UUID, replace: true}
	// The committed prefix publishes the complete current selection. A copied
	// reminder would keep instructing the model to use a previous list.
	tail := slices.DeleteFunc(window[end+1:], IsToolReminder)
	ids := make(map[string]string, len(tail))
	for _, message := range tail {
		ids[message.UUID] = newID()
	}
	for _, message := range tail {
		oldUUID := message.UUID
		message.UUID, message.ParentUUID = ids[oldUUID], plan.tip
		message.emptyUUID, message.emptyParent = false, false
		message.UsageBoundaryUUID, message.emptyBoundary = ids[message.UsageBoundaryUUID], false
		stampMessage(&message, timestamp)
		plan.nodes = append(plan.nodes, Node{Message: &message})
		plan.tip = message.UUID
	}
	if next != nil {
		message := *next
		message.UUID, message.ParentUUID = newID(), plan.tip
		message.emptyUUID, message.emptyParent = false, false
		stampMessage(&message, timestamp)
		plan.nodes = append(plan.nodes, Node{Message: &message})
		plan.tip = message.UUID
	}
	root.UsageBoundaryUUID = plan.tip
	return plan, chain.validate(plan)
}

func renderCompactNode(interval []Message, summary string) string {
	blocks := []string{CompactPrefix + " " + summary}
	if last := lastUserText(interval); last != "" {
		blocks = append(blocks, compactBlock("last-user-message", last))
	}
	read, modified := collectFileOps(interval)
	if len(read) != 0 {
		blocks = append(blocks, compactBlock("read-files", strings.Join(read, "\n")))
	}
	if len(modified) != 0 {
		blocks = append(blocks, compactBlock("modified-files", strings.Join(modified, "\n")))
	}
	return strings.Join(blocks, "\n\n")
}

func compactBlock(tag, body string) string {
	return "<" + tag + ">\n" + body + "\n</" + tag + ">"
}

func lastUserText(interval []Message) string {
	for i := len(interval) - 1; i >= 0; i-- {
		message := interval[i]
		if message.Role == RoleUser && message.Sender.UserText() && trimSpace(message.Text()) != "" {
			return message.Text()
		}
	}
	for _, message := range interval {
		if message.Role == RoleSystem {
			continue
		}
		if message.Sender == SenderCompaction {
			_, body, found := strings.Cut(message.Text(), "<last-user-message>\n")
			if end := strings.LastIndex(body, "\n</last-user-message>"); found && end >= 0 {
				return body[:end]
			}
		}
		break
	}
	return ""
}

func collectFileOps(interval []Message) (read, modified []string) {
	var touches []string
	modifiedPaths := make(map[string]bool)
	calls := make(map[string]ToolCall)
	for _, message := range interval {
		// Call IDs are local to one assistant message and its following tool results.
		if message.Role != RoleTool {
			clear(calls)
			if message.Role == RoleAssistant {
				for _, call := range message.ToolCalls() {
					calls[call.ID] = call
				}
			}
			continue
		}
		call := calls[message.ToolCallID]
		delete(calls, message.ToolCallID)
		if message.ToolSuccess == nil || !*message.ToolSuccess {
			continue
		}
		if call.Name != "Read" && call.Name != "Edit" && call.Name != "Write" {
			continue
		}
		var args RawRecord
		if json.Unmarshal(call.Arguments, &args) == nil {
			path := textField(args, "path")
			if trimSpace(path) == "" {
				continue
			}
			modifiedPaths[path] = modifiedPaths[path] || call.Name != "Read"
			touches = append(touches, path)
		}
	}
	seen := make(map[string]bool)
	for i := len(touches) - 1; i >= 0; i-- {
		path := touches[i]
		if seen[path] {
			continue
		}
		seen[path] = true
		if modifiedPaths[path] {
			modified = append(modified, path)
		} else {
			read = append(read, path)
		}
	}
	return read, modified
}
