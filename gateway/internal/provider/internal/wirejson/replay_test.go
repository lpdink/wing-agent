package wirejson_test

import (
	"encoding/json"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider/internal/wirejson"
)

func TestEncodedToolPayloadPreservesWireOrderAndStableCacheIdentity(t *testing.T) {
	// Function arguments keep the model's key order. Cache comparison ignores that order.
	raw := json.RawMessage(`{"output":["<a&b>",null,true],"id":9007199254740993}`)
	encoded, err := wirejson.Marshal(raw)
	if err != nil || string(encoded) != string(raw) {
		t.Fatalf("encoded %q error=%v", encoded, err)
	}
	args, err := wirejson.ToolArguments(encoded)
	if err != nil || args != `{"output": ["<a&b>", null, true], "id": 9007199254740993}` {
		t.Fatalf("arguments %q error=%v", args, err)
	}
	canonical, err := wirejson.Canonical([]byte(args))
	if err != nil || canonical != `{"id":9007199254740993,"output":["<a&b>",null,true]}` {
		t.Fatalf("canonical %q error=%v", canonical, err)
	}
	if partial, err := wirejson.Marshal(raw[:len(raw)-1]); err == nil || partial != nil {
		t.Fatalf("incomplete arguments encoded as %q err=%v", partial, err)
	}
}
