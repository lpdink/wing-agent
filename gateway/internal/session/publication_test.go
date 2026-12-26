package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestTerminalEventsAreConfirmedAtPublication(t *testing.T) {
	for _, fail := range []bool{false, true} {
		name := "success"
		if fail {
			name = "error"
		}
		t.Run(name, func(t *testing.T) {
			ctx := testContext(t)
			const id = "terminal-history"
			started, finish := make(chan struct{}), make(chan struct{})
			defer func() {
				select {
				case <-finish:
				default:
					close(finish)
				}
			}()
			type observation struct {
				event Event
				rows  []publicationRow
				err   error
			}
			var reader storage.MessageLog
			capture := func(event Event) observation {
				rows, err := readPublicationRows(reader, event.RequestID, isTerminalEvent)
				return observation{event, rows, err}
			}
			observer, sender := make(chan observation, 2), make(chan observation, 5)
			service, file, _ := fileService(t, ctx, Options{
				Run: func(ctx context.Context, turn *Turn) Result {
					if err := turn.CommitInput(ctx); err != nil {
						return Result{Err: err}
					}
					if turn.RequestID != "first" {
						return Result{Text: "queued turn"}
					}
					close(started)
					select {
					case <-finish:
					case <-ctx.Done():
						return Result{Err: ctx.Err()}
					}
					if fail {
						return Result{Err: errors.New("terminal test failure")}
					}
					return Result{Text: "first turn"}
				},
				OnEvent: func(event Event) {
					if event.Type == "turn_result" {
						observer <- capture(event)
					}
				},
			})
			if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
				t.Fatal(err)
			}
			var err error
			reader, err = file.OpenLog(id)
			if err != nil {
				t.Fatal(err)
			}
			defer reader.Seal()
			if err := service.Subscribe(ctx, ctx, id, "inspect-during-send", false, nil, func(events ...Event) bool {
				for _, event := range events {
					if isTerminalEvent(event.Type) {
						sender <- capture(event)
					}
				}
				return true
			}); err != nil {
				t.Fatal(err)
			}
			if err := service.Post(ctx, id, Input{RequestID: "first", Content: "first"}); err != nil {
				t.Fatal(err)
			}
			select {
			case <-started:
			case <-ctx.Done():
				t.Fatal("first turn did not reach its completion gate")
			}
			if err := service.Post(ctx, id, Input{RequestID: "second", Content: "queued"}); err != nil {
				t.Fatal(err)
			}
			close(finish)

			check := func(stream <-chan observation, request, kind string, want []string, willRunAgain bool) {
				t.Helper()
				select {
				case got := <-stream:
					if got.err != nil || got.event.Type != kind || got.event.RequestID != request || got.event.WillRunAgain != willRunAgain {
						t.Fatalf("unexpected event publication: %+v", got)
					}
					var confirmed []string
					var uuid string
					for _, row := range got.rows {
						confirmed = append(confirmed, row.Type)
						if row.Type == kind {
							uuid = row.UUID
						}
					}
					if !slices.Equal(confirmed, want) || uuid == "" || uuid != got.event.UUID {
						t.Fatalf("%s %s was published with confirmed history %v, want %v (UUID %q, want %q)", request, kind, confirmed, want, uuid, got.event.UUID)
					}
				case <-ctx.Done():
					t.Fatalf("waiting for %s %s: %v", request, kind, ctx.Err())
				}
			}
			first := []string{"turn_result", "done"}
			if fail {
				first = []string{"turn_result", "error", "done"}
			}
			second := []string{"turn_result", "done"}
			check(observer, "first", "turn_result", first, true)
			for _, kind := range first {
				check(sender, "first", kind, first, true)
			}
			check(observer, "second", "turn_result", second, false)
			for _, kind := range second {
				check(sender, "second", kind, second, false)
			}
		})
	}
}

type publicationRow struct {
	Type      string `json:"type"`
	UUID      string `json:"uuid"`
	RequestID string `json:"request_id"`
}

func readPublicationRows(log storage.MessageLog, request string, include func(string) bool) ([]publicationRow, error) {
	var rows []publicationRow
	var decodeErr error
	err := log.Scan(func(line json.RawMessage) bool {
		var row publicationRow
		decodeErr = json.Unmarshal(line, &row)
		if decodeErr != nil {
			return false
		}
		if row.RequestID == request && include(row.Type) {
			rows = append(rows, row)
		}
		return true
	})
	return rows, errors.Join(err, decodeErr)
}

func isTerminalEvent(kind string) bool {
	return kind == "turn_result" || kind == "error" || kind == "done"
}

func TestInputLifecycleIsConfirmedBeforeCommitNotification(t *testing.T) {
	ctx := testContext(t)
	service, file, _ := fileService(t, ctx, Options{})
	const id = "committed-input"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	reader, err := file.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Seal()
	observed := make(chan error, 1)
	if err := service.Subscribe(ctx, ctx, id, "read-at-input-commit", false, nil, func(events ...Event) bool {
		for _, event := range events {
			if event.Type != "user_message_committed" {
				continue
			}
			rows, err := readPublicationRows(reader, event.RequestID, func(kind string) bool {
				return kind == "user_message_accepted" || kind == "turn_started"
			})
			if err == nil && (len(rows) != 2 || rows[0].Type != "user_message_accepted" || rows[1].Type != "turn_started") {
				err = fmt.Errorf("confirmed input lifecycle at commit notification: %v", rows)
			}
			observed <- err
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "input", Content: "one"}); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-observed:
		if err != nil {
			t.Fatal(err)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
}
