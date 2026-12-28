package storage

import (
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"testing"
)

func TestOpenHistoryForTraceUsesConfirmedPrefix(t *testing.T) {
	root := t.TempDir()
	store, err := NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	id := "confirmed"
	if _, err := store.ClaimID(id); err != nil {
		t.Fatal(err)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`{"uuid":"first","role":"user","content":"first"}`)}); err != nil {
		t.Fatal(err)
	}
	dir := filepath.Join(root, id)
	path := filepath.Join(dir, historyFile)
	original, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := store.writeAppendIntent(dir, historyAppendIntent{PreviousSize: int64(len(original))}); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, append(original, []byte("unconfirmed tail\n")...), 0o600); err != nil {
		t.Fatal(err)
	}
	file, size, frozen, err := store.OpenHistoryForTrace(t.Context(), id)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	bounded, err := io.ReadAll(io.LimitReader(file, size))
	if err != nil || size != int64(len(original)) || frozen || string(bounded) != string(original) {
		t.Fatalf("snapshot: %s %d %v %v", bounded, size, frozen, err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, _, _, err := store.OpenHistoryForTrace(ctx, id); err != context.Canceled {
		t.Fatalf("canceled open: %v", err)
	}
}
