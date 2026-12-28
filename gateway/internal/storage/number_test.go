package storage

import (
	"bytes"
	"encoding/json"
	"errors"
	"math"
	"strings"
	"testing"
)

func TestStoredNumbersSurviveMetadataRewrite(t *testing.T) {
	huge := strings.Repeat("7", 5000)
	raw := []byte(`{"session_name":"literal Infinity","max_turns":-92233720368547758080,"unused":NaN,"usage":{"llm_calls":9007199254740993,"prompt_tokens":` + huge + `,"completion_tokens":1e999999999999999999999}}`)
	m, err := decodeMetadata(raw)
	must(t, err)
	if m.MaxTurns == nil || *m.MaxTurns != math.MinInt64 || m.Usage == nil || m.Usage.LLMCalls != 9007199254740993 || m.Usage.PromptTokens != math.MaxInt64 || m.Usage.CompletionTokens != math.MaxInt64 {
		t.Fatalf("unexpected projections %+v", m)
	}
	m.Tags = []string{"retained"}
	for _, store := range []testStore{openFileStore(t), NewMemory()} {
		must(t, store.SaveMetadata("numbers", m))
		saved, err := store.LoadMetadata("numbers")
		must(t, err)
		data, err := encodeMetadata(*saved)
		must(t, err)
		var fields struct {
			MaxTurns    json.Number            `json:"max_turns"`
			SessionName string                 `json:"session_name"`
			Usage       map[string]json.Number `json:"usage"`
		}
		must(t, json.Unmarshal(data, &fields))
		if fields.MaxTurns != "-92233720368547758080" || fields.SessionName != "literal Infinity" ||
			fields.Usage["llm_calls"] != "9007199254740993" || fields.Usage["prompt_tokens"] != json.Number(huge) ||
			fields.Usage["completion_tokens"] != "1e999999999999999999999" {
			t.Errorf("%s changed stored numbers: %.250s", store.Name(), data)
		}
	}
	for _, input := range []string{`{"yolo":1.00000000000000000001}`, `{"max_turns":2.00000000000000001}`, `{"usage":{"turns":1e-400}}`} {
		if _, err := decodeMetadata([]byte(input)); err == nil {
			t.Errorf("rounded %s", input)
		}
	}
}

func TestOnlyDiskReadsAcceptNonfiniteNumbers(t *testing.T) {
	store := openFileStore(t)
	raw := []byte(`{"ordered":{"z":9007199254740993,"a":1e400},"value":[NaN,Infinity,-Infinity],"text":"quoted \"NaN\""}`)
	normalized := bytes.Replace(raw, []byte(`[NaN,Infinity,-Infinity]`), []byte(`[null,null,null]`), 1)
	path := pathIn(pathIn(store.root, "session"), "pending_compact.json")
	writeAt(t, path, raw)
	log, err := store.OpenLog("session")
	must(t, err)
	got, err := log.ReadAux("pending_compact")
	must(t, err)
	if !bytes.Equal(got, normalized) {
		t.Fatalf("read view %s", got)
	}
	for _, backend := range []testStore{store, NewMemory()} {
		log, err := backend.OpenLog("session")
		must(t, err)
		if err := log.WriteAux("pending_compact", raw); !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("%s wrote invalid aux: %v", backend.Name(), err)
		}
		if result, err := log.AppendBatch([]json.RawMessage{normalized, raw}); result != NotCommitted || !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("%s wrote invalid history: %v %v", backend.Name(), result, err)
		}
		if got := readRecords(t, log); len(got) != 0 {
			t.Fatalf("partial batch: %s", got)
		}
		appendRecord(t, log, string(normalized))
		if got := readRecords(t, log); len(got) != 1 || got[0] != string(normalized) {
			t.Fatalf("history changed: %s", got)
		}
	}
	assertHistoryBytes(t, path, raw)
	index := pathIn(pathIn(store.root, archiveDir), archiveIndex)
	writeAt(t, index, []byte(`{"sessions":[{"id":"session","tags":[],"archived_at":"2026-01-01T15:30:01.123456","extra":Infinity}]}`))
	entries, _, dirty := readArchiveIndex(index)
	if dirty || len(entries) != 1 || entries[0].ArchivedAt == nil || *entries[0].ArchivedAt != "2026-01-01T15:30:01.123456" {
		t.Fatalf("archive index %+v dirty=%t", entries, dirty)
	}
}

func TestMetadataPreservesUnexpandedIntegers(t *testing.T) {
	m, err := decodeMetadata([]byte(`{"max_turns":1e4097,"usage":{"cached_tokens":-1.3e5000}}`))
	must(t, err)
	if m.MaxTurns == nil || *m.MaxTurns != math.MaxInt || m.Usage == nil || m.Usage.CachedTokens != math.MinInt64 {
		t.Fatalf("wrong bounds: %+v", m)
	}
	store := openFileStore(t)
	must(t, store.SaveMetadata("exact", m))
	saved, err := store.LoadMetadata("exact")
	must(t, err)
	data, err := encodeMetadata(*saved)
	must(t, err)
	if !bytes.Contains(data, []byte(`"max_turns":1e4097`)) || !bytes.Contains(data, []byte(`"cached_tokens":-1.3e5000`)) {
		t.Fatalf("changed unexpanded integers: %s", data)
	}
}

func TestMetadataRejectsNonWriterScalars(t *testing.T) {
	for _, token := range []string{`null`, `true`, `false`, `"3"`, `" +3_000.0 "`, `3.0`, `2e1`, `1e4096`, `0e5000`, `90071992547409930e-1`, `9223372036854775811.0`} {
		for _, input := range []string{`{"max_turns":` + token + `}`, `{"usage":{"turns":` + token + `}}`} {
			if _, err := decodeMetadata([]byte(input)); err == nil {
				t.Errorf("accepted %s", input)
			}
		}
	}
	for _, key := range []string{"yolo", "thinking"} {
		for _, token := range []string{`null`, `"YES"`, `"off"`, `"true"`, `1`, `0`, `1.0`, `1e0`} {
			input := `{"` + key + `":` + token + `}`
			if _, err := decodeMetadata([]byte(input)); err == nil {
				t.Errorf("accepted %s", input)
			}
		}
	}
}
