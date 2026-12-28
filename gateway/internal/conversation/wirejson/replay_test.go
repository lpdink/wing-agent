package wirejson_test

import (
	"encoding/json"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

func TestEncodedToolPayloadPreservesWireOrderAndNumbers(t *testing.T) {
	// Function arguments keep the model's key order. Raw object inputs retain it too.
	raw := json.RawMessage(`{"output":["<a&b>",null,true],"id":9007199254740993}`)
	encoded, err := wirejson.Marshal(raw)
	if err != nil || string(encoded) != string(raw) {
		t.Fatalf("encoded %q error=%v", encoded, err)
	}
	args, err := wirejson.Prompt(encoded)
	if err != nil || args != `{"output": ["<a&b>", null, true], "id": 9007199254740993}` {
		t.Fatalf("arguments %q error=%v", args, err)
	}
	input, err := wirejson.Object(encoded)
	if err != nil || string(input) != string(raw) {
		t.Fatalf("input %q error=%v", input, err)
	}
	if partial, err := wirejson.Marshal(raw[:len(raw)-1]); err == nil || partial != nil {
		t.Fatalf("incomplete arguments encoded as %q err=%v", partial, err)
	}
}
