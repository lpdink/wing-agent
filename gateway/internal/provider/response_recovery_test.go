package provider_test

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestShortHTTPBodyRetriesWithoutCommittingThePrefix(t *testing.T) {
	for _, tc := range []struct {
		name   string
		stream bool
		status int
		prefix string
	}{
		{"stream", true, 200, `data: {"choices":[{"delta":{"content":"partial"}}]}` + "\n\n"},
		{"summary", false, 200, `{"choices":[{"message":{"content":"partial"}}]}`},
		{"error body", true, 503, "partial"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var requests atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				if requests.Add(1) == 1 {
					w.Header().Set("Content-Length", fmt.Sprint(len(tc.prefix)+1))
					w.WriteHeader(tc.status)
					fmt.Fprint(w, tc.prefix)
					return
				}
				w.Header().Set("x-request-id", "second")
				if tc.stream {
					writeEvents(w, `{"choices":[{"delta":{"content":"whole"}}]}`, "[DONE]")
				} else {
					fmt.Fprint(w, `{"choices":[{"message":{"content":"whole"}}]}`)
				}
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{BaseURL: upstream.URL, MaxRetries: 1})
			var retries, finals int
			result, err := client.Generate(t.Context(), provider.Call{Stream: tc.stream}, func(f provider.Frame) {
				if retry := f.Retry; retry != nil {
					retries++
					if retry.Exhausted || retry.Attempt != 1 ||
						!errors.Is(retry.Err, io.ErrUnexpectedEOF) || provider.ErrorClass(retry.Err) != "connect" {
						t.Errorf("short body: %+v", retry)
					}
				}
				if f.Blocks != nil {
					finals++
				}
			})
			if err != nil || !result.Final || requests.Load() != 2 || retries != 1 || finals != 1 ||
				result.Usage == nil || result.Usage.RequestID != "second" || len(result.Blocks) != 1 || result.Blocks[0].Text != "whole" {
				t.Fatalf("result %+v, retries=%d finals=%d requests=%d err=%v", result, retries, finals, requests.Load(), err)
			}
		})
	}
}

func TestCancelRetryAndRejectClosedPool(t *testing.T) {
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		if requests.Add(1) == 1 {
			writeEvents(w, `{"choices":[{"delta":{"content":"draft"}}]}`, `{"error":{"code":"capacity"}}`)
			return
		}
		writeEvents(w, `{"choices":[{"delta":{"content":"new"}}]}`, "[DONE]")
	}))
	defer upstream.Close()
	cfg := provider.Config{Name: "model", BaseURL: upstream.URL, MaxRetries: 1, MaxRetryDelay: time.Minute}
	pool, err := provider.NewPool([]provider.Config{cfg})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	call := provider.Call{Stream: true}
	partial, err := pool.Generate(ctx, cfg.Name, call, func(f provider.Frame) {
		if retry := f.Retry; retry != nil {
			if retry.Exhausted || retry.Delay <= 0 || !strings.Contains(retry.Err.Error(), "capacity") {
				t.Errorf("retry %+v", retry)
			}
			cancel()
		}
	})
	if !errors.Is(err, context.Canceled) || partial.Final || len(partial.Blocks) != 1 || partial.Blocks[0].Text != "draft" ||
		pool.Inflight()[cfg.Name] != 0 || requests.Load() != 1 {
		t.Fatalf("partial %+v, inflight %v, err %v", partial, pool.Inflight(), err)
	}
	skipped, err := pool.Generate(ctx, cfg.Name, call, func(f provider.Frame) {
		t.Errorf("pre-cancelled call emitted %+v", f)
	})
	if !errors.Is(err, context.Canceled) || skipped.Attempt != 0 || len(skipped.Blocks) != 0 || requests.Load() != 1 {
		t.Fatalf("pre-cancelled call: %+v, err %v", skipped, err)
	}
	got, err := pool.Generate(t.Context(), cfg.Name, call, nil)
	if err != nil || !got.Final || len(got.Blocks) != 1 || got.Blocks[0].Text != "new" {
		t.Fatalf("reuse: %+v (%v)", got, err)
	}
	pool.Close()
	if _, err := pool.Reset([]provider.Config{cfg}); !errors.Is(err, provider.ErrClosed) {
		t.Fatalf("reset after close: %v", err)
	}
	var frames []provider.Frame
	_, err = pool.Generate(t.Context(), cfg.Name, call, func(f provider.Frame) { frames = append(frames, f) })
	if !errors.Is(err, provider.ErrClosed) || len(frames) != 1 || frames[0].Retry == nil ||
		!frames[0].Retry.Exhausted || provider.ErrorClass(frames[0].Retry.Err) != "closed" || requests.Load() != 2 {
		t.Fatalf("closed pool: %+v (%v)", frames, err)
	}
}

func TestMalformedSummaryRetriesBeforePublishingToolBlocks(t *testing.T) {
	for _, tc := range []struct {
		protocol         provider.Protocol
		malformed, valid string
	}{
		{provider.Anthropic, `{"content":"invalid"}`, `{
			"content":[
				{"type":"redacted_thinking","data":"opaque"},
				{"type":"server_tool_use","name":"web_search"},
				{"type":"web_search_tool_result"},
				{"type":"tool_use","name":"Read","id":"call","input":null},
				{"type":"text","text":"summary"}
			],"usage":{"output_tokens":3}}`},
		{provider.OpenAI, `{"choices":["not a choice"]}`, `{
			"choices":[{"message":{"content":"summary","tool_calls":[
				{"id":"call","function":{"name":"Read","arguments":"{}"}}
			]}}],"usage":{"completion_tokens":3}}`},
	} {
		t.Run(string(tc.protocol), func(t *testing.T) {
			var requests atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				if requests.Add(1) == 1 {
					fmt.Fprint(w, tc.malformed)
					return
				}
				fmt.Fprint(w, tc.valid)
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{Protocol: tc.protocol, BaseURL: upstream.URL, MaxRetries: 1})
			var frames []provider.Frame
			result, err := client.Generate(t.Context(), provider.Call{}, func(f provider.Frame) { frames = append(frames, f) })
			if err != nil || !result.Final || !result.ToolAttempted || result.Usage == nil || result.Usage.CompletionTokens != 3 {
				t.Fatalf("result %+v, err %v", result, err)
			}
			if len(frames) != 2 || frames[0].Retry == nil || frames[0].Retry.Exhausted || frames[0].Blocks != nil ||
				frames[1].Attempt != 2 || frames[1].Text != "summary" || !reflect.DeepEqual(result.Blocks, frames[1].Blocks) {
				t.Fatalf("result %+v, frames %+v, err %v", result, frames, err)
			}
			calls := frames[1].ToolCalls
			if len(calls) != 1 || calls[0].ID != "call" || string(calls[0].Input) != "{}" {
				t.Fatalf("unexpected client calls %+v", calls)
			}
			if tc.protocol == provider.Anthropic && (len(result.Blocks) != 3 || !result.Blocks[0].Redacted ||
				result.Blocks[0].Signature == nil || *result.Blocks[0].Signature != "opaque") {
				t.Fatalf("lost redaction or replayed server tools: %+v", result.Blocks)
			}
		})
	}
}

func TestFragmentedToolUnicodeErrorsStayWithTheirCall(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		// The first surrogate is in the SSE envelope. The others are escapes in the nested arguments.
		writeEvents(w,
			`{"choices":[{"delta":{"tool_calls":[`+
				`{"index":0,"id":"outer","function":{"name":"Read","arguments":"{\"path\":\"\udc00"}},`+
				`{"index":1,"id":"broken","function":{"name":"Read","arguments":"{\"path\":\"\\ud800"}},`+
				`{"index":2,"id":"pair","function":{"name":"Read","arguments":"{\"path\":\"\\ud83d"}}`+
				`]}}]}`,
			`{"choices":[{"delta":{"tool_calls":[`+
				`{"index":2,"function":{"arguments":"\\ude00\"}"}},`+
				`{"index":0,"function":{"arguments":"\"}"}},`+
				`{"index":1,"function":{"arguments":"\\u0061\"}"}}`+
				`]},"finish_reason":"tool_calls"}]}`, "[DONE]")
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL})
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, nil)
	if err != nil || !result.Final || result.Unfinished != 0 || len(result.Blocks) != 3 {
		t.Fatalf("result %+v err %v", result, err)
	}
	for i, id := range []string{"outer", "broken"} {
		call := result.Blocks[i]
		if call.ID != id || call.InputError == nil || !strings.Contains(*call.InputError, "UTF-8") || string(call.Input) != "{}" {
			t.Errorf("unsafe arguments for %s: %+v", id, call)
		}
	}
	call := result.Blocks[2]
	if call.ID != "pair" || call.InputError != nil || string(call.Input) != `{"path":"\ud83d\ude00"}` {
		t.Fatalf("valid split pair lost: %+v", call)
	}
}
