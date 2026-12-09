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

func loadChain(log storage.MessageLog, logger *slog.Logger, id string) (*conversation.Chain, error) {
	var nodes []conversation.Node
	err := log.Scan(func(line json.RawMessage) bool {
		raw, err := conversation.ParseRecord(line)
		if err == nil {
			var node conversation.Node
			node, err = conversation.DecodeNode(raw)
			if err == nil {
				nodes = append(nodes, node)
			}
		}
		if err != nil {
			logger.Debug("Skipping unreadable session history record", "session_id", id, "error", err)
		}
		return true
	})
	if err != nil {
		return nil, err
	}
	return conversation.NewChain(nodes), nil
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

// record appends an already validated service operation at the actor's commit
// point. Turn message appends use the split authorization/settlement path.
func (st *state) record(plan conversation.HistoryPlan) error {
	if err := st.managed.openLog(); err != nil {
		return err
	}
	if err := appendPlan(st.managed.log, plan); err != nil {
		return err
	}
	return st.chain.Apply(plan)
}

func (st *state) persistEvent(event Event) (Event, error) {
	record := event.Wire()
	delete(record, "type")
	node := conversation.Node{Event: &conversation.Event{Type: event.Type, Payload: record}}
	plan, err := st.chain.PlanAppend([]conversation.Node{node}, messageID, event.CreatedAt)
	if err == nil {
		err = st.record(plan)
	}
	if err != nil {
		return event, fmt.Errorf("persist %s: %w", event.Type, err)
	}
	event.UUID = plan.Tip()
	committed, _ := st.chain.Find(event.UUID)
	wire, err := committed.Event.Wire()
	if err != nil {
		return event, err
	}
	event.wire = wire
	_ = json.Unmarshal(wire["request_id"], &event.RequestID)
	_ = json.Unmarshal(wire["created_at"], &event.CreatedAt)
	return event, nil
}

// publishRequired exposes a durable event only after storage confirms it.
// Terminal recovery uses publish, which can still notify subscribers on error.
func (st *state) publishRequired(event Event) error {
	if st.managed != nil && conversation.EventPersists(event.Type) {
		if st.writing {
			return errCommitInFlight
		}
		var err error
		event, err = st.persistEvent(stampEvent(event))
		if err != nil {
			return err
		}
	}
	st.publish(event)
	return nil
}
