package storage

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"testing"
)

func readFixture(t *testing.T, name string) []byte {
	t.Helper()
	data, err := os.ReadFile(filepath.Join("testdata", name))
	must(t, err)
	return data
}

func TestColdPythonStorageFixture(t *testing.T) {
	store := openFileStore(t)
	const id = "python-fixture"
	dir := pathIn(pathIn(store.root, archiveDir), id)
	media := readFixture(t, "python_media.bin")
	mediaID := fmt.Sprintf("%x", sha256.Sum256(media))
	file := readFixture(t, "python_upload.txt")
	writeAt(t, pathIn(dir, historyFile), readFixture(t, "python_history.jsonl"))
	writeAt(t, pathIn(dir, metadataFile), readFixture(t, "python_metadata.json"))
	writeAt(t, pathIn(pathIn(dir, filesDir), "report.txt"), file)
	writeAt(t, pathIn(pathIn(dir, mediaDir), mediaID), media)
	writeAt(t, pathIn(pathIn(store.root, archiveDir), archiveIndex), readFixture(t, "python_archive_index.json"))
	entries, err := store.ListArchived()
	must(t, err)
	if len(entries) != 1 || entries[0].ID != id || entries[0].Name == nil || *entries[0].Name != "Fixture 会话" || entries[0].ArchivedAt == nil || *entries[0].ArchivedAt != "2026-12-09T12:00:00" {
		t.Fatalf("lost Python archive snapshot: %+v", entries)
	}
	must(t, store.Unarchive(id))
	meta, err := store.LoadMetadata(id)
	must(t, err)
	if meta == nil || meta.MaxTurns == nil || *meta.MaxTurns != math.MaxInt || meta.Tools == nil || *meta.Tools == nil || len(*meta.Tools) != 0 || meta.Yolo == nil || *meta.Yolo || meta.ModelID == nil || *meta.ModelID != "from-python" {
		t.Fatalf("invalid Python snapshot: %+v", meta)
	}
	updated := "retitled"
	meta.SessionName = &updated
	must(t, store.SaveMetadata(id, *meta))
	written, err := os.ReadFile(pathIn(pathIn(store.root, id), metadataFile))
	must(t, err)
	if !bytes.Contains(written, []byte(`"max_turns":9223372036854775808`)) || !bytes.Contains(written, []byte(`"session_name":"retitled"`)) ||
		!bytes.Contains(written, []byte(`"tools":[]`)) || !bytes.Contains(written, []byte(`"yolo":false`)) {
		t.Fatal(string(written))
	}
	storedMedia, err := store.ReadMedia(id, mediaID)
	must(t, err)
	if !bytes.Equal(storedMedia, media) {
		t.Fatal("media changed during restore")
	}
	storedFile, err := store.WriteFile(id, "report.txt", file)
	must(t, err)
	if storedFile.Name != "report.txt" {
		t.Fatal(storedFile)
	}

	log, err := store.OpenLog(id)
	must(t, err)
	var records []json.RawMessage
	must(t, log.Scan(func(record json.RawMessage) bool {
		records = append(records, record)
		return true
	}))
	if len(records) != 3 || !bytes.Contains(records[1], []byte(`"parent_uuid": "u"`)) || !bytes.Contains(records[2], []byte(`"parent_uuid": "a"`)) ||
		!bytes.Contains(records[1], []byte(`"nan": null, "pos": null, "neg": null, "text": "literal Infinity and NaN"`)) ||
		!bytes.Contains(records[1], []byte(`9007199254740993`)) {
		t.Fatalf("legacy context relationships or content changed: %s", records)
	}
	copied, err := store.OpenLog("copied")
	must(t, err)
	result, err := copied.AppendBatch(records)
	if result != Committed || err != nil {
		t.Fatalf("raw fork write failed: %v %v", result, err)
	}
	copyRecords := readRecords(t, copied)
	if len(copyRecords) != 3 || !json.Valid([]byte(copyRecords[1])) || !bytes.Contains([]byte(copyRecords[1]), []byte(`"nan":null`)) {
		t.Fatalf("raw fork records cannot be read: %v", copyRecords)
	}
}

func TestMetadataDiskCoercionsAndExactKeys(t *testing.T) {
	for _, data := range []string{
		`{"session_name":"discard","tools":[null]}`,
		`{"session_name":"discard","usage":{"llm_calls":null}}`,
		`{"session_name":"discard","tags":[null]}`,
	} {
		if _, err := decodeMetadata([]byte(data)); err == nil {
			t.Fatalf("accepted invalid metadata: %s", data)
		}
	}
	meta, err := decodeMetadata([]byte(`{"session_name":"canonical","SESSION_NAME":"unknown","model_id":"chosen","yolo":"off","thinking":1.0,"max_turns":" +3_000.0 ","tools":[],"usage":{"llm_calls":"2.0","LLM_CALLS":9000,"tool_calls":true},"tag_meta":{"wrong":null,"a":{"ADDED_AT":4},"b":{"added_at":4}}}`))
	must(t, err)
	if meta.SessionName == nil || *meta.SessionName != "canonical" || meta.ModelID == nil || *meta.ModelID != "chosen" ||
		meta.Yolo == nil || *meta.Yolo || meta.Thinking == nil || !*meta.Thinking || meta.MaxTurns == nil || *meta.MaxTurns != 3000 ||
		meta.Tools == nil || len(*meta.Tools) != 0 || meta.Usage == nil || meta.Usage.LLMCalls != 2 || meta.Usage.ToolCalls != 1 || len(meta.TagMeta) != 1 || meta.TagMeta["a"].AddedAt != nil {
		t.Fatalf("invalid normalized metadata: %+v", meta)
	}
}

func TestHistoryWriteValidatesUnicodeAndLegacyNumerics(t *testing.T) {
	store := openFileStore(t)
	log, err := store.OpenLog("validation")
	must(t, err)
	for _, raw := range []string{`{"surrogate":"\ud800"}`, `{"surrogate":"\udc00"}`, `{"invalid":NaN5}`, `{"invalid":-NaN}`, `{"invalid":[NaN,Infinity,-Infinity]}`} {
		if result, err := log.AppendBatch([]json.RawMessage{json.RawMessage(raw)}); result != NotCommitted || !errors.Is(err, ErrInvalidRecord) {
			t.Fatalf("unexpected write of %s: %v %v", raw, result, err)
		}
	}
	if exists, err := store.Exists("validation"); exists || err != nil {
		t.Fatalf("invalid batch materialized history: %t %v", exists, err)
	}
	appendRecord(t, log, `{"literal":"\\ud800","media":"\ud83d\udc4b","legacy":[null,null,null]}`)
	if got := readRecords(t, log); len(got) != 1 || got[0] != `{"literal":"\\ud800","media":"\ud83d\udc4b","legacy":[null,null,null]}` {
		t.Fatal(got)
	}
}
