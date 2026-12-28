package provider

import (
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestSnapshotFrameCopiesBlocksAndPending(t *testing.T) {
	for _, tc := range []struct {
		protocol  Protocol
		textIndex int
		chunks    []string
	}{
		{protocol: OpenAI, chunks: []string{
			`{"choices":[{"delta":{"content":"prefix","tool_calls":[{"index":0,"id":"done","function":{"name":"Read","arguments":"["}}]},"finish_reason":"tool_calls"}]}`,
			`{"choices":[{"delta":{"tool_calls":[{"index":7,"id":"second","function":{"name":"Write","arguments":"{\"second\":"}},{"index":6,"function":{"arguments":"{"}},{"index":4,"id":"first","function":{"name":"Read","arguments":"{\"first\":"}}]}}]}`,
		}},
		{protocol: Anthropic, textIndex: 1, chunks: []string{
			`{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}`,
			`{"type":"content_block_start","index":1,"content_block":{"type":"text"}}`,
			`{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"prefix"}}`,
			`{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"done","name":"Read"}}`,
			`{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"["}}`,
			`{"type":"content_block_stop","index":2}`,
			`{"type":"content_block_start","index":7,"content_block":{"type":"tool_use","id":"second","name":"Write"}}`,
			`{"type":"content_block_delta","index":7,"delta":{"type":"input_json_delta","partial_json":"{\"second\":"}}`,
			`{"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"first","name":"Read"}}`,
			`{"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"{\"first\":"}}`,
		}},
	} {
		t.Run(string(tc.protocol), func(t *testing.T) {
			var acc Accumulator
			acc.begin(1, tc.protocol, "fixture")
			for _, chunk := range tc.chunks {
				if _, err := acc.stream(chunk); err != nil {
					t.Fatal(err)
				}
			}
			blocks, pending := acc.SnapshotFrame()
			wantPending := []PendingTool{
				{ID: "first", Name: "Read", ArgsFragment: `{"first":`},
				{ID: "second", Name: "Write", ArgsFragment: `{"second":`},
			}
			if len(blocks) != tc.textIndex+2 || blocks[tc.textIndex].Text != "prefix" || !reflect.DeepEqual(pending, wantPending) {
				t.Fatalf("blocks = %+v, pending = %+v", blocks, pending)
			}
			tool := &blocks[tc.textIndex+1]
			if tool.Type != conversation.BlockToolUse || tool.ID != "done" || string(tool.Input) != "{}" || tool.InputError == nil {
				t.Fatalf("completed tool = %+v", tool)
			}
			full := acc.Snapshot()
			if !reflect.DeepEqual(blocks, full.Blocks) || !reflect.DeepEqual(pending, full.Pending) {
				t.Fatalf("frame differs from full snapshot: %+v / %+v / %+v", blocks, pending, full)
			}

			blocks[tc.textIndex].Text = "edited"
			tool.Input[0] = '['
			*tool.InputError = "edited"
			if tc.protocol == Anthropic {
				if blocks[0].Signature == nil || *blocks[0].Signature != "sig" {
					t.Fatalf("thinking signature = %+v", blocks[0])
				}
				*blocks[0].Signature = "edited"
			}
			pending[0] = PendingTool{ID: "edited"}
			blocks, pending = acc.SnapshotFrame()
			if !reflect.DeepEqual(blocks, full.Blocks) || !reflect.DeepEqual(pending, wantPending) {
				t.Fatalf("editing the returned snapshot changed the accumulator: %+v / %+v", blocks, pending)
			}
		})
	}
}

func TestSnapshotFramePreservesEmptyTerminalArray(t *testing.T) {
	var acc Accumulator
	if blocks, pending := acc.SnapshotFrame(); blocks != nil || pending != nil {
		t.Fatalf("unstarted snapshot = %#v / %#v", blocks, pending)
	}
	acc.begin(0, Anthropic, "fixture")
	if blocks, pending := acc.SnapshotFrame(); blocks != nil || pending != nil {
		t.Fatalf("zero attempt snapshot = %#v / %#v", blocks, pending)
	}
	for _, protocol := range []Protocol{OpenAI, Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			acc.begin(1, protocol, "fixture")
			if protocol == OpenAI {
				acc.finishOpenAI()
			} else if _, err := acc.stream(`{"type":"message_stop"}`); err != nil {
				t.Fatal(err)
			}
			blocks, pending := acc.SnapshotFrame()
			full := acc.Snapshot()
			if blocks == nil || len(blocks) != 0 || pending != nil || !full.Final || !reflect.DeepEqual(blocks, full.Blocks) {
				t.Fatalf("terminal snapshot = %#v / %#v / %+v", blocks, pending, full)
			}
		})
	}
}
