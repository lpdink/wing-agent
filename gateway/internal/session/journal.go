package session

import (
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func loadChain(log storage.MessageLog, logger *slog.Logger, id string) (*conversation.Chain, *conversation.TurnEnd, error) {
	chain, result, _, err := loadChainRecovered(log, logger, id, nil)
	return chain, result, err
}

// loadChainRecovered restores the active window and, when metadata needs
// reconciliation, follows summary links from the same fixed snapshot instead
// of rescanning or re-decompressing the whole log.
func loadChainRecovered(log storage.MessageLog, logger *slog.Logger, id string, meta *storage.Metadata) (*conversation.Chain, *conversation.TurnEnd, bool, error) {
	var decoder conversation.HistoryDecoder
	var chain *conversation.Chain
	var result *conversation.TurnEnd
	var retainedChecked bool
	skip := func(err error) {
		if logger != nil {
			logger.Debug("Skipping unreadable session history record", "session_id", id, "error", err)
		}
	}
	err := storage.ScanWithProjection(log, func(snapshot *storage.HistorySnapshot) (bool, error) {
		var err error
		chain, result, err = conversation.RestoreWindowLogged(snapshot, skip)
		if err != nil {
			return false, err
		}
		if chain == nil {
			return false, nil
		}
		if result == nil && meta != nil && needsTurnResult(meta) {
			result, err = conversation.RetainedTurnEndWindow(snapshot, chain)
			if err != nil {
				return false, err
			}
			retainedChecked = true
		}
		return true, nil
	}, func(line json.RawMessage) bool {
		if err := decoder.AppendLine(line); err != nil {
			skip(err)
		}
		return true
	})
	if err != nil {
		return nil, nil, false, err
	}
	if chain == nil {
		chain, result = decoder.Restore()
		retainedChecked = true
	}
	return chain, result, retainedChecked, nil
}

func appendPlan(log storage.MessageLog, plan conversation.HistoryPlan) error {
	records, err := plan.Records()
	if err != nil {
		return err
	}
	return appendRecords(log, records)
}

func appendRecords(log storage.MessageLog, records []conversation.RawRecord) error {
	lines, err := encodeHistoryRecords(records)
	if err != nil {
		return err
	}
	return historyWriteError(log.AppendBatch(lines))
}

func encodeHistoryRecords(records []conversation.RawRecord) ([]json.RawMessage, error) {
	lines := make([]json.RawMessage, 0, len(records))
	for _, record := range records {
		line, err := conversation.EncodeRecord(record)
		if err != nil {
			return nil, err
		}
		lines = append(lines, line)
	}
	return lines, nil
}

func historyWriteError(outcome storage.WriteResult, err error) error {
	switch outcome {
	case storage.Committed:
		return nil
	case storage.Indeterminate:
		return errors.Join(ErrUncertainHistory, err)
	default:
		if err == nil {
			err = errors.New("history append was not committed")
		}
		if errors.Is(err, fs.ErrPermission) {
			//lint:ignore ST1005 The permission marker is part of the public turn result.
			return fmt.Errorf("Permission denied: %w", err)
		}
		return err
	}
}

func stamp(now time.Time) string { return now.Local().Format("2006-01-02T15:04:05.000000") }

// installHistory is the single active-state installation point for committed
// plans. Replacements swap in a fresh active chain after confirmation.
func (st *state) installHistory(plan conversation.HistoryPlan) error {
	next, err := st.chain.Install(plan)
	if err != nil {
		return err
	}
	st.chain = next
	return nil
}

// record appends an already validated service operation at the actor's commit
// point. Turn message appends use the split authorization/settlement path.
func (st *state) record(plan conversation.HistoryPlan) error {
	if err := appendPlan(st.managed.log, plan); err != nil {
		return err
	}
	return st.installHistory(plan)
}

// persistEvents confirms the durable records in publication order. It only
// replaces the live envelopes after the complete history plan has settled.
func (st *state) persistEvents(events []Event) error {
	var nodes []conversation.Node
	var positions []int
	for i, event := range events {
		if event.wire != nil || !conversation.EventPersists(event.Type) {
			continue
		}
		payload := event.Wire()
		delete(payload, "type")
		nodes = append(nodes, conversation.Node{Event: &conversation.Event{
			UUID: messageID(), Type: event.Type, Timestamp: event.CreatedAt, Payload: payload,
		}})
		positions = append(positions, i)
	}
	if len(nodes) == 0 {
		return nil
	}
	plan, err := st.chain.PlanAppend(nodes, messageID, events[positions[0]].CreatedAt)
	if err != nil {
		return err
	}
	if err := st.record(plan); err != nil {
		return err
	}
	for index, position := range positions {
		event := &events[position]
		event.UUID = nodes[index].Event.UUID
		committed, _ := st.chain.Find(event.UUID)
		wire, err := committed.Event.Wire()
		if err != nil {
			return err
		}
		event.wire = wire
		_ = json.Unmarshal(wire["request_id"], &event.RequestID)
		_ = json.Unmarshal(wire["created_at"], &event.CreatedAt)
	}
	return nil
}

// publishRequired exposes a durable event only after storage confirms it.
// Recovery notifications still use publish when history cannot be written.
func (st *state) publishRequired(event Event) error {
	if st.managed == nil || !conversation.EventPersists(event.Type) {
		st.publish(event)
		return nil
	}
	if st.writeDone != nil {
		return errCommitInFlight
	}
	events := []Event{stampEvent(event)}
	if err := st.persistEvents(events); err != nil {
		return fmt.Errorf("persist %s: %w", event.Type, err)
	}
	st.lastActive = time.Now()
	st.publishPrepared(events...)
	return nil
}

type branchTargetKind uint8

const (
	branchTargetAbsent branchTargetKind = iota
	branchTargetMessage
	branchTargetEvent
)

// scanBranchTarget resolves an active-window miss against the durable log on
// demand. Unreadable rows are skipped like normal decoding.
func scanBranchTarget(log storage.MessageLog, uuid string) (branchTargetKind, error) {
	kind := branchTargetAbsent
	err := log.Scan(func(line json.RawMessage) bool {
		node, ok := conversation.DecodeHistoryLine(line)
		if !ok {
			return true
		}
		id := ""
		if node.Message != nil {
			id = node.Message.UUID
		} else if node.Event != nil {
			id = node.Event.UUID
		}
		if id != uuid {
			return true
		}
		if node.Message != nil {
			kind = branchTargetMessage
		} else {
			kind = branchTargetEvent
		}
		return true
	})
	return kind, err
}

// resolveAbsentBranchTarget only reads further when the active window did not
// contain the target. A real read failure stays explicit.
func (st *state) resolveAbsentBranchTarget(target string, err error) (error, error) {
	missing, ok := errors.AsType[*conversation.BranchTargetNotFoundError](err)
	if !ok || missing.IsEvent() {
		return err, nil
	}
	if st.managed == nil || st.managed.log == nil {
		return err, nil
	}
	kind, scanErr := scanBranchTarget(st.managed.log, target)
	if scanErr != nil {
		return nil, scanErr
	}
	switch kind {
	case branchTargetMessage:
		return fmt.Errorf("UUID %q: %w", target, conversation.ErrOutsideWindow), nil
	case branchTargetEvent:
		return conversation.NewBranchTargetNotFound(target, true), nil
	default:
		return err, nil
	}
}
