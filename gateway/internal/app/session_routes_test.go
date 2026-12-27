package app

import (
	"context"
	"errors"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestListChangesMatchSnapshotInNotificationOrder(t *testing.T) {
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"a", "z"} {
		if err := store.SaveMetadata(id, storage.Metadata{SessionName: &id, Tags: []string{id}}); err != nil {
			t.Fatal(err)
		}
	}
	cfg := metricsTestConfig(t, filepath.Join(t.TempDir(), "core", "config.yaml"), "")
	service := session.NewService(t.Context(), session.Options{File: store, Config: func() *settings.Config { return cfg }})
	defer service.Close(t.Context())
	transport := &sessionTransport{service: service}
	snapshot, err := transport.ListRows(t.Context())
	if err != nil || len(snapshot) != 2 || snapshot[0].ID != "a" || snapshot[1].ID != "z" {
		t.Fatalf("snapshot: %+v, %v", snapshot, err)
	}
	ids := []string{"z", "missing", "a"}
	rows, err := transport.ListChanges(t.Context(), ids)
	if err != nil || !reflect.DeepEqual(rows, []*httpapi.SessionListRow{&snapshot[1], nil, &snapshot[0]}) {
		t.Fatalf("delta: %+v, %v", rows, err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if rows, err := transport.ListChanges(ctx, ids); !errors.Is(err, context.Canceled) || rows != nil {
		t.Fatalf("canceled delta: %+v, %v", rows, err)
	}
}
