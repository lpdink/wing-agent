package app

import (
	"context"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

const (
	httpWireNumbersFile = "session_numbers_wire.json"
	httpWireNumbersID   = "numbers"
)

func httpWireLargeUsage() conversation.Usage {
	var usage conversation.Usage
	usage.SetTokenCounts("9223372036854775808", json.Number("1"+strings.Repeat("0", 500)), "19")
	return usage
}

func httpWireNumbers(t *testing.T, h coverageGateway, root string, files *storage.FileStore) map[string]string {
	const id = httpWireNumbersID
	const call = "call-numbers"
	args := coverageJSON(t, coverageFields{
		"path": "1e400", "count": 42, "scale": 0.125, "signed": json.Number("-9223372036854775808"),
		"precise": json.Number("0.12345678901234567890123456789"),
		"nested": []json.Number{
			"1e400", "1e-500", "1.00000000000000001", "-1e400", "9223372036854775808",
			"18446744073709551616", "-9223372036854775809", "9223372036854775808.0", "9007199254740993.0",
		},
		"usage": coverageFields{"prompt_tokens": json.Number("1e500"), "content": "quoted \"1e-500\""},
	})
	httpWireSaveHistory(t, files, id, []conversation.Message{
		{Role: conversation.RoleUser, Content: new("before tool")},
		{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockToolUse, Name: "Read", ID: call, Input: args}}},
		{Role: conversation.RoleTool, ToolCallID: call, Content: new("retained result"), ToolSuccess: new(true)},
		{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "after tool"}}},
	})
	// Write numeric disk inputs with the JSON encoder, then cold-resume through
	// the production reader. The public integer spelling may differ after load.
	responses := map[string]string{}
	for _, tc := range []struct{ session, key, prompt, completion, projected string }{
		{id, "info", "9223372036854775808.0", "17", "9223372036854775808"},
		{"power", "info_power", "1e500", "17", "1" + strings.Repeat("0", 500)},
		{"exponent", "info_exponent", "1e5000", "-9223372036854775809", "1e5000"},
	} {
		if err := files.SaveMetadata(tc.session, storage.Metadata{SessionName: new(tc.session)}); err != nil {
			t.Fatal(err)
		}
		path := filepath.Join(root, tc.session, "metadata.json")
		meta := storage.Metadata{SessionName: new(tc.session), TemplateName: new("default")}
		disk := struct {
			storage.Metadata
			Usage map[string]json.Number `json:"usage"`
		}{meta, map[string]json.Number{
			"prompt_tokens": json.Number(tc.prompt), "completion_tokens": json.Number(tc.completion),
			"cached_tokens": "9007199254740993", "llm_calls": "-9223372036854775808", "turns": "14",
			"llm_time_ms": "9223372036854775807", "tool_time_ms": "1",
		}}
		if err := os.WriteFile(path, coverageJSON(t, disk), 0600); err != nil {
			t.Fatal(err)
		}
		request := coverageJSON(t, coverageFields{"session_id": tc.session})
		resumed := h.request(t, "POST", "/api/session/resume", request, "application/json", "", 200)
		if tc.session == id {
			responses["resume"] = string(resumed)
		}
		raw := h.request(t, "GET", "/api/session/info?session_id="+tc.session, nil, "", "", 200)
		var info struct {
			Usage map[string]json.RawMessage `json:"usage"`
		}
		if err := json.Unmarshal(raw, &info); err != nil || string(info.Usage["prompt_tokens"]) != tc.projected ||
			string(info.Usage["completion_tokens"]) != tc.completion {
			t.Fatalf("%s: unexpected exact counts: %s (%v)", tc.key, raw, err)
		}
		responses[tc.key] = string(raw)
	}
	responses["get"] = string(h.request(t, "GET", "/api/session/get?session_id="+id, nil, "", "", 200))
	if !strings.Contains(responses["get"], string(args)) {
		t.Fatalf("lost tool arguments: %s", responses["get"])
	}
	aside := coverageJSON(t, coverageMessage(id, "numbers-aside", "question"))
	responses["aside"] = string(h.request(t, "POST", "/api/session/aside", aside, "application/json", "", 200))
	compact := coverageJSON(t, coverageFields{"session_id": id})
	responses["compact"] = string(h.request(t, "POST", "/api/session/compact", compact, "application/json", "", 200))
	responses["cache"] = httpWireLargeCache(t)
	return responses
}

func httpWireLargeCache(t *testing.T) string {
	db, err := sqlite.Open(t.Context(), filepath.Join(t.TempDir(), "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	// Each call fits SQLite's signed range. Their exact aggregate does not.
	err = db.WithTx(t.Context(), sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		for range 2 {
			_, err := q.ExecContext(t.Context(), `INSERT INTO cache_call
 (session_id,ts,fp,purpose,model,provider,prompt,cached,expected,verdict,segment_count)
 VALUES(?, ?, 'key','main','model','provider',?,?,?,'hit',1)`,
				httpWireNumbersID, httpWireCreated, int64(math.MaxInt64), int64(math.MaxInt64), int64(math.MaxInt64))
			if err != nil {
				return err
			}
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	wire := httpapi.New(httpapi.Options{Register: func(router *httpapi.Router) {
		registerCacheRoutes(router, cacheledger.New(db, nil), func(_ context.Context, id string) (string, error) { return id, nil })
	}})
	defer wire.Close()
	return string(httpWireCall(t, wire, "GET", "/api/session/cache?session_id="+httpWireNumbersID, nil, 200))
}
