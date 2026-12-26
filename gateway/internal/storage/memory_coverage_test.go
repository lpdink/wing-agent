package storage

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"testing"
)

func TestCoverageMemoryAssetsRespectCopyAndNamingContracts(t *testing.T) {
	store := NewMemory()
	const id = "session"
	content := []byte("stored media")
	digest := sha256.Sum256(content)
	key := hex.EncodeToString(digest[:])
	if present, err := store.MediaExists(id, key); err != nil || present {
		t.Fatalf("missing media = %t, %v", present, err)
	}
	if err := store.WriteMedia(id, key, []byte("different content")); err == nil {
		t.Fatal("created a media object under a digest for different bytes")
	}
	if err := store.WriteMedia(id, key, content); err != nil {
		t.Fatal(err)
	}
	content[0] = 'X'
	if read, err := store.ReadMedia(id, key); err != nil || string(read) != "stored media" {
		t.Fatalf("stored bytes = %q, %v", read, err)
	} else {
		read[0] = 'Y'
	}
	if read, err := store.ReadMedia(id, key); err != nil || string(read) != "stored media" {
		t.Fatalf("mutating the read changed stored bytes: %q, %v", read, err)
	}
	if err := store.WriteMedia(id, "bad-hash", nil); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid media ID: %v", err)
	}
	if _, err := store.ReadMedia(id, "bad-hash"); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid media read ID: %v", err)
	}
	if _, err := store.WriteFile(id, "../escaped", nil); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid filename: %v", err)
	}
	longName := strings.Repeat("a", maxNameBytes-4) + ".txt"
	for _, fixture := range []struct{ name, body, want string }{
		{"draft.txt", "old", "draft.txt"},
		{"draft.txt", "new", "draft-2.txt"},
		{"draft.txt", "new", "draft-2.txt"},
		{longName, "old", longName},
	} {
		ref, err := store.WriteFile(id, fixture.name, []byte(fixture.body))
		if err != nil || ref.Name != fixture.want || ref.Bytes != len(fixture.body) {
			t.Fatalf("file write %q = %+v, %v, want %q", fixture.name, ref, err, fixture.want)
		}
	}
	if _, err := store.WriteFile(id, longName, []byte("new")); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("collision beyond valid filename length: %v", err)
	}
}

func TestCoverageMemoryLogAuxAndSealing(t *testing.T) {
	const id = "session"
	store := NewMemory()
	if err := store.SaveMetadata(id, Metadata{}); err != nil {
		t.Fatal(err)
	}
	if actual, err := store.ResolveID(id); err != nil || actual != "" {
		t.Fatalf("empty metadata created an ID: %q, %v", actual, err)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(`[]`)}); result != NotCommitted || !errors.Is(err, ErrInvalidRecord) {
		t.Fatalf("invalid append = %v, %v", result, err)
	}
	if err := log.WriteAux("pending_compact", json.RawMessage(`[]`)); !errors.Is(err, ErrInvalidRecord) {
		t.Fatalf("invalid auxiliary document: %v", err)
	}
	if err := log.WriteAux("../escape", json.RawMessage(`{}`)); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid auxiliary write key: %v", err)
	}
	if _, err := log.ReadAux("../escape"); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid auxiliary read key: %v", err)
	}
	if err := log.DeleteAux("../escape"); !errors.Is(err, ErrInvalidName) {
		t.Fatalf("invalid auxiliary delete key: %v", err)
	}
	const key = "pending_compact"
	original := json.RawMessage(`{"summary":"first"}`)
	if err := log.WriteAux(key, bytes.Clone(original)); err != nil {
		t.Fatal(err)
	}
	log.Seal()
	if err := log.WriteAux(key, json.RawMessage(`{"summary":"replacement"}`)); !errors.Is(err, ErrSealed) {
		t.Fatalf("sealed auxiliary write: %v", err)
	}
	if err := log.DeleteAux(key); !errors.Is(err, ErrSealed) {
		t.Fatalf("sealed auxiliary delete: %v", err)
	}
	second, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	if value, err := second.ReadAux(key); err != nil || !bytes.Equal(value, original) {
		t.Fatalf("read auxiliary after seal: %s, %v", value, err)
	}
	if err := second.DeleteAux(key); err != nil {
		t.Fatal(err)
	}
	if value, err := log.ReadAux(key); err != nil || value != nil {
		t.Fatalf("read auxiliary after deletion: %s, %v", value, err)
	}
}
