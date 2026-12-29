package turn

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type testJournal func([]conversation.Message) error

func (appendBatch testJournal) Append(_ context.Context, messages []conversation.Message) error {
	if appendBatch == nil {
		return nil
	}
	return appendBatch(messages)
}

func localSession(t *testing.T, run session.RunTurn, history []conversation.Message) (context.Context, *session.Session, <-chan session.Event) {
	t.Helper()
	return localSessionWithJournal(t, run, history, testJournal(nil))
}

func localSessionWithJournal(t *testing.T, run session.RunTurn, history []conversation.Message, journal session.Journal) (context.Context, *session.Session, <-chan session.Event) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	t.Cleanup(cancel)
	s := session.New(ctx, "turn-fixture", journal, history, run)
	t.Cleanup(func() {
		cleanup, stop := context.WithTimeout(context.Background(), 2*time.Second)
		defer stop()
		if err := s.Close(cleanup); err != nil {
			t.Error(err)
		}
	})
	events := make(chan session.Event, 128)
	if err := s.Attach(ctx, "test", true, func(session.Snapshot) bool { return true }, func(batch ...session.Event) bool {
		for _, event := range batch {
			select {
			case events <- event:
			default:
				t.Error("event queue is full")
				return false
			}
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	return ctx, s, events
}

func awaitEvent(t *testing.T, ctx context.Context, events <-chan session.Event, kind string) session.Event {
	t.Helper()
	for {
		select {
		case event := <-events:
			if event.Type == kind {
				return event
			}
		case <-ctx.Done():
			t.Fatalf("waiting for %s: %v", kind, ctx.Err())
		}
	}
}

func fixtureTool(t *testing.T, name string) (tools.Snapshot, []conversation.ToolDeclaration) {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{name})
	bound, err := tools.Bind(bindings)
	if err != nil || len(bound.Declarations()) != 1 {
		t.Fatalf("bind %s: %v", name, err)
	}
	declaration, err := json.Marshal(struct {
		Type     string            `json:"type"`
		Function tools.Declaration `json:"function"`
	}{"function", bound.Declarations()[0]})
	if err != nil {
		t.Fatal(err)
	}
	return bound, []conversation.ToolDeclaration{{Name: name, Namespace: "default", OpenAI: declaration}}
}

func TestProviderToolRoundtrip(t *testing.T) {
	for _, protocol := range []provider.Protocol{provider.OpenAI, provider.Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()
			if err := os.WriteFile(filepath.Join(dir, "note.txt"), []byte("hello\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			snapshot, declarations := fixtureTool(t, "Read")
			requests := make(chan map[string]any, 2)
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				path := "/chat/completions"
				if protocol == provider.Anthropic {
					path = "/v1/messages"
				}
				if req.Method != http.MethodPost || req.URL.Path != path {
					t.Errorf("unexpected model request: %s %s", req.Method, req.URL.Path)
				}
				var body map[string]any
				if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
					t.Error(err)
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				requests <- body
				w.Header().Set("Content-Type", "text/event-stream")
				fixtureSSE(w, protocol, len(body["messages"].([]any)) < 3)
			}))
			defer upstream.Close()
			disabled := false
			pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: protocol, BaseURL: upstream.URL, ExplicitCacheMode: &disabled}})
			if err != nil {
				t.Fatal(err)
			}
			defer pool.Close()
			binding := Binding{Model: "wire-model", Provider: "fixture", Tools: snapshot, Declarations: declarations,
				System: conversation.SystemPrompt{Base: "system", Append: "append"}, Thinking: &disabled,
				Invocation: tools.Invocation{CWD: dir}, GenerationRetry: &RetryPolicy{}}
			runner := New(Dependencies{Generate: pool.Generate, Resolve: func(context.Context, *session.Turn) (Binding, error) { return binding, nil }})
			ctx, s, events := localSession(t, runner.Run, nil)
			if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "read it", OriginSessionID: "origin"}); err != nil {
				t.Fatal(err)
			}
			firstAssistant := awaitEvent(t, ctx, events, "assistant_turn").Data.(fields)
			lastAssistant := awaitEvent(t, ctx, events, "assistant_turn").Data.(fields)
			result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
			if result.Err != nil || result.Rounds != 2 || result.Text != "done" || result.Usage.PromptTokens != 20 {
				t.Fatalf("unexpected turn result: %+v", result)
			}
			state, err := s.Snapshot(ctx)
			if err != nil || len(state.Messages) != 4 {
				t.Fatalf("unexpected history: %+v (%v)", state, err)
			}
			if firstAssistant["ts"] != state.Messages[1].Timestamp || lastAssistant["ts"] != state.Messages[3].Timestamp {
				t.Fatalf("assistant timestamps differ from confirmed history: %v / %v", firstAssistant["ts"], lastAssistant["ts"])
			}
			message := state.Messages[2]
			if message.Role != conversation.RoleTool || message.ToolCallID != "read-1" || message.ToolSuccess == nil || !*message.ToolSuccess || !strings.Contains(message.Text(), "hello") {
				t.Fatalf("bad tool result: %+v (%q)", message, message.Text())
			}
			for index, got := range []map[string]any{<-requests, <-requests} {
				want := expectedBody(protocol, declarations[0].OpenAI, index == 1, message.Text())
				if !reflect.DeepEqual(got, want) {
					t.Errorf("request %d\n got: %#v\nwant: %#v", index+1, got, want)
				}
			}
		})
	}
}

func fixtureSSE(w io.Writer, protocol provider.Protocol, callTool bool) {
	if protocol == provider.OpenAI {
		if callTool {
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"reading","tool_calls":[{"index":0,"id":"read-1","function":{"name":"Read","arguments":"{\"path\":\"note.txt\"}"}}]},"finish_reason":"tool_calls"}]}`+"\n\n")
		} else {
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}`+"\n\n")
		}
		fmt.Fprint(w, `data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}`+"\n\n", "data: [DONE]\n\n")
		return
	}
	fmt.Fprint(w, `data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}`+"\n\n",
		`data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`+"\n\n")
	text, reason := "done", "end_turn"
	if callTool {
		text, reason = "reading", "tool_use"
	}
	fmt.Fprintf(w, `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":%q}}`+"\n\n", text)
	fmt.Fprint(w, `data: {"type":"content_block_stop","index":0}`+"\n\n")
	if callTool {
		fmt.Fprint(w, `data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"read-1","name":"Read","input":{}}}`+"\n\n",
			`data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"note.txt\"}"}}`+"\n\n",
			`data: {"type":"content_block_stop","index":1}`+"\n\n")
	}
	fmt.Fprintf(w, `data: {"type":"message_delta","delta":{"stop_reason":%q},"usage":{"output_tokens":2}}`+"\n\n", reason)
	fmt.Fprint(w, `data: {"type":"message_stop"}`+"\n\n")
}

func expectedBody(protocol provider.Protocol, declaration json.RawMessage, followup bool, result string) map[string]any {
	var tool map[string]any
	_ = json.Unmarshal(declaration, &tool)
	args := map[string]any{"path": "note.txt"}
	user := "[wing] comes from wing session: origin\n\nread it"
	if protocol == provider.OpenAI {
		messages := []any{fields{"role": "system", "content": "system\n\nappend"}, fields{"role": "user", "content": user}}
		if followup {
			messages = append(messages,
				fields{"role": "assistant", "content": "reading", "tool_calls": []any{fields{"id": "read-1", "type": "function", "function": fields{"name": "Read", "arguments": `{"path": "note.txt"}`}}}},
				fields{"role": "tool", "tool_call_id": "read-1", "content": result})
		}
		return normalizedBody(fields{"model": "wire-model", "messages": messages, "stream": true, "stream_options": fields{"include_usage": true},
			"tools": []any{tool}, "enable_thinking": false, "preserve_thinking": true})
	}
	fn := tool["function"].(map[string]any)
	anthropicTool := fields{"name": fn["name"], "description": fn["description"], "input_schema": fn["parameters"]}
	messages := []any{fields{"role": "user", "content": []any{fields{"type": "text", "text": user}}}}
	if followup {
		messages = append(messages, fields{"role": "assistant", "content": []any{fields{"type": "text", "text": "reading"}, fields{"type": "tool_use", "id": "read-1", "name": "Read", "input": args}}},
			fields{"role": "user", "content": []any{fields{"type": "tool_result", "tool_use_id": "read-1", "content": result}}})
	}
	return normalizedBody(fields{"model": "wire-model", "messages": messages, "system": "system\n\nappend", "max_tokens": 128000,
		"stream": true, "tools": []any{anthropicTool}, "thinking": fields{"type": "disabled"}})
}

func normalizedBody(value fields) map[string]any {
	data, _ := json.Marshal(value)
	var body map[string]any
	_ = json.Unmarshal(data, &body)
	return body
}

func TestInterruptPairsCompletedCallsAndDropsPendingArguments(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, `data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`+"\n\n",
			`data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`+"\n\n",
			`data: {"type":"content_block_stop","index":0}`+"\n\n",
			`data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"complete","name":"Read","input":{}}}`+"\n\n",
			`data: {"type":"content_block_stop","index":1}`+"\n\n",
			`data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"pending","name":"Read","input":{}}}`+"\n\n",
			`data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}`+"\n\n")
		w.(http.Flusher).Flush()
		<-req.Context().Done()
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: provider.Anthropic, BaseURL: upstream.URL}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	progress := make(chan provider.PendingTool, 1)
	runner := New(Dependencies{
		Generate: pool.Generate,
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "wire-model", Provider: "fixture"}, nil
		},
		PublishStream: func(ctx context.Context, active *session.Turn, update StreamUpdate) error {
			for _, pending := range update.Pending {
				if pending.ID == "pending" && pending.ArgsFragment != "" {
					progress <- pending
				}
			}
			return active.EmitBlocks(ctx, update.Blocks, update.Events...)
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "partial input"}); err != nil {
		t.Fatal(err)
	}
	for {
		fragment := awaitEvent(t, ctx, events, "tool_call_stream").Data.(fields)
		if fragment["tool_call_id"] == "pending" && fragment["args_fragment"] != "" {
			break
		}
	}
	select {
	case tool := <-progress:
		if tool.Name != "Read" || tool.ArgsFragment != `{"path":` {
			t.Fatalf("unexpected pending tool: %+v", tool)
		}
	default:
		t.Fatal("pending tool was missing from the matching stream progress cut")
	}
	state, err := s.Snapshot(ctx)
	if err != nil || len(state.Uncommitted) != 2 || state.Uncommitted[1].ID != "complete" {
		t.Fatalf("uncommitted after partial event: %+v (%v)", state, err)
	}
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "interrupted")
	state, err = s.Snapshot(ctx)
	if err != nil || len(state.Messages) != 3 || len(state.Uncommitted) != 0 || state.Status != "idle" {
		t.Fatalf("history after interrupt: %+v (%v)", state, err)
	}
	assistant, result := state.Messages[1], state.Messages[2]
	if calls := assistant.ToolCalls(); assistant.Text() != "partial" || assistant.StopReason == nil || *assistant.StopReason != "interrupted" || len(calls) != 1 || calls[0].ID != "complete" {
		t.Errorf("invalid interrupted assistant: %+v", assistant)
	}
	if result.ToolCallID != "complete" || result.Text() != "Tool call interrupted by user." || result.ToolSuccess == nil || *result.ToolSuccess {
		t.Errorf("invalid interrupted result: %+v", result)
	}
}

func TestInvalidCallBatchCannotPublishOrDispatch(t *testing.T) {
	for name, id := range map[string]string{"empty": "", "blank": " \t", "duplicate": "save"} {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			bound, decls := fixtureTool(t, "Write")
			binding := Binding{Model: "writer", Tools: bound, Declarations: decls, Invocation: tools.Invocation{CWD: dir, Yolo: true}}
			call := conversation.Block{Type: conversation.BlockToolUse, Name: "Write", ID: "save", Input: json.RawMessage(`{"path":"note","content":"saved"}`)}
			other := call
			other.ID = id
			batches := [][]conversation.Block{{call, other}, {call}, {{Type: conversation.BlockText, Text: "done"}}}
			runner := New(Dependencies{
				Resolve: func(context.Context, *session.Turn) (Binding, error) { return binding, nil },
				Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
					if len(batches) == 0 {
						return provider.Result{}, fmt.Errorf("unexpected generation")
					}
					blocks := batches[0]
					batches = batches[1:]
					return provider.Result{Final: true, Blocks: blocks}, nil
				},
			})
			ctx, owner, events := localSession(t, runner.Run, nil)
			if err := owner.Post(ctx, session.Input{RequestID: "bad", Content: "write"}); err != nil {
				t.Fatal(err)
			}
			var failed bool
			for !failed {
				select {
				case event := <-events:
					switch event.Type {
					case "assistant_turn", "tool_call_result", "tool_result_turn":
						t.Fatalf("invalid batch published %s", event.Type)
					case "turn_result":
						result := event.Data.(session.Result)
						var reasons []string
						if err := json.Unmarshal(event.Wire()["errors"], &reasons); err != nil || len(reasons) != 1 || !strings.Contains(reasons[0], "tool call ID") || result.Subtype != "error_during_execution" || result.Err == nil {
							t.Fatalf("unexpected terminal: %+v, reasons %v, err %v", result, reasons, err)
						}
						failed = true
					}
				case <-ctx.Done():
					t.Fatal(ctx.Err())
				}
			}
			awaitEvent(t, ctx, events, "done")
			path := filepath.Join(dir, "note")
			if _, err := os.Stat(path); !os.IsNotExist(err) {
				t.Fatalf("invalid batch touched note: %v", err)
			}
			if err := owner.Post(ctx, session.Input{RequestID: "good", Content: "try again"}); err != nil {
				t.Fatal(err)
			}
			receipt := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
			result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
			if data, err := os.ReadFile(path); err != nil || string(data) != "saved" || receipt["tool_call_id"] != "save" || receipt["tool_success"] != true || result.Subtype != "success" || result.Text != "done" {
				t.Fatalf("valid reuse: %+v, %v, file %q, %v", result, receipt, data, err)
			}
		})
	}
}
