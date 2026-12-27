package provider_test

import (
	"context"
	"encoding/json"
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

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func newClient(t *testing.T, cfg provider.Config) *provider.Min {
	t.Helper()
	client, err := provider.New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(client.Close)
	return client
}

func writeEvents(w http.ResponseWriter, events ...string) {
	w.Header().Set("Content-Type", "text/event-stream")
	for _, event := range events {
		fmt.Fprintf(w, "data: %s\n\n", event)
	}
}

func TestOpenAIEOFAndIndexedArguments(t *testing.T) {
	long := strings.Repeat("文", 30000)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("x-request-id", "oai-1")
		fmt.Fprint(w, ": ping\r\n\r\ndata: []\r\ndata: invalid\r\n\r\n")
		fmt.Fprint(w, "event: chunk\rdata: {\"choices\": [\r\ndata: {\"delta\":{\"reasoning_content\":\"think\"}}]}\r\r")
		encoded, _ := json.Marshal(long)
		writeEvents(w,
			`{"choices":[{"delta":{"content":`+string(encoded)+`}}]}`,
			`{"choices":[{"delta":{"tool_calls":[{"index":4,"id":"first","function":{"name":"Read","arguments":"{\"z\":9007199254740993"}},{"index":2,"function":{"arguments":"[1]"}}]}}]}`,
			`{"choices":[{"delta":{"tool_calls":[{"index":2,"id":"second","function":{"name":"Edit"}},{"index":4,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}`,
			`{"choices":[],"usage":{"prompt_tokens":9007199254740993,"completion_tokens":42,"prompt_tokens_details":{"cached_tokens":7}}}`,
		)
		fmt.Fprint(w, "data: {\"choices\":[{\"delta\":{\"content\":\"discard\"}}]}\n")
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL})
	var frames []provider.Frame
	acc := new(provider.Accumulator)
	result, err := client.Generate(t.Context(), provider.Call{Model: "model", Stream: true, Accumulator: acc}, func(frame provider.Frame) {
		frames = append(frames, frame)
		snapshot := acc.Snapshot()
		if len(frame.ToolDeltas) == 1 && !frame.ToolDeltas[0].Final && (snapshot.Unfinished != 2 || len(snapshot.Pending) != 1) {
			t.Errorf("pending snapshot %+v", snapshot)
		}
	})
	if err != nil || !result.Final || len(result.Blocks) != 4 {
		t.Fatalf("final=%v block count=%d err=%v", result.Final, len(result.Blocks), err)
	}
	blocks := result.Blocks
	if blocks[0].Thinking != "think" || blocks[1].Text != long || blocks[2].ID != "first" || string(blocks[2].Input) != `{"z":9007199254740993}` || blocks[3].ID != "second" || blocks[3].InputError == nil || !strings.HasSuffix(*blocks[3].InputError, "\n[1]") {
		t.Fatal("unexpected completed reasoning, text, or calls")
	}
	if len(frames) != 6 || frames[4].Usage.PromptTokens != 9007199254740993 || frames[5].Usage.PromptTokens != 0 || result.Usage.CompletionTokens != 42 || result.Usage.CachedTokens != 7 || result.Usage.RequestID != "oai-1" || result.Usage.TokensPerSecond <= 0 || *result.StopReason != "tool_calls" {
		t.Fatalf("usage %+v, frames %d", result.Usage, len(frames))
	}
}

func TestAnthropicFinalAndTruncation(t *testing.T) {
	for _, terminal := range []bool{false, true} {
		t.Run(fmt.Sprint(terminal), func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("request-id", "anth-1")
				writeEvents(w,
					`{"type":"message_start","message":{"usage":{"input_tokens":2,"output_tokens":1,"cache_read_input_tokens":7,"cache_creation_input_tokens":4}}}`,
					`{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"pending","name":"Write","input":{"ignore":true}}}`,
					`{"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"opaque"}}`,
					`{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"ignored"}}`,
					`{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"ignored"}}`,
					`{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"one"}}`,
					`{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"reply"}}`,
					`{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}`,
					`{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"two"}}`,
					`{"type":"content_block_start","index":5,"content_block":{"type":"tool_use","id":"done","name":"Read"}}`,
					`{"type":"content_block_stop","index":5}`,
					`{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"input_tokens":0,"output_tokens":5,"cache_creation_input_tokens":0}}`,
				)
				if terminal {
					writeEvents(w, `{"type":"message_stop"}`)
				}
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{Protocol: provider.Anthropic, BaseURL: upstream.URL, MaxRetries: 2})
			var finals int
			result, err := client.Generate(t.Context(), provider.Call{Stream: true}, func(frame provider.Frame) {
				if frame.Blocks != nil {
					finals++
				}
			})
			if err != nil || result.Final != terminal || result.Attempt != 1 || (finals == 1) != terminal || result.Unfinished != 1 || len(result.Pending) != 1 || result.Pending[0].ArgsFragment != `{"x":` || len(result.Blocks) != 4 {
				t.Fatalf("result %+v, finals=%d, err=%v", result, finals, err)
			}
			blocks := result.Blocks
			if blocks[0].Signature == nil || *blocks[0].Signature != "onetwo" || blocks[0].Thinking != "" || blocks[1].Text != "reply" || !blocks[2].Redacted || *blocks[2].Signature != "opaque" || blocks[3].ID != "done" || string(blocks[3].Input) != `{}` {
				t.Fatalf("blocks %+v", blocks)
			}
			if result.Usage.RequestID != "anth-1" || *result.StopReason != "max_tokens" || terminal && (result.Usage.PromptTokens != 7 || result.Usage.CachedTokens != 7 || result.Usage.CompletionTokens != 5) || !terminal && result.Usage.PromptTokens != 0 {
				t.Fatalf("usage %+v", result.Usage)
			}
		})
	}
}

func TestNonStreamingSummary(t *testing.T) {
	for _, test := range []struct {
		protocol provider.Protocol
		body     string
	}{
		{provider.OpenAI, `{"choices":[{"message":{"content":"<summary>hello</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":8,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":3}}}`},
		{provider.Anthropic, `{"content":[{"type":"thinking","signature":"sig","thinking":"hold"},{"type":"text","text":"<summary>hello</summary>"}],"stop_reason":"end_turn","usage":{"input_tokens":4,"cache_read_input_tokens":3,"cache_creation_input_tokens":1,"output_tokens":2}}`},
	} {
		t.Run(string(test.protocol), func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var body map[string]json.RawMessage
				if json.NewDecoder(r.Body).Decode(&body) != nil || string(body["stream"]) != "false" {
					t.Error("expected a nonstreaming POST")
				}
				fmt.Fprint(w, test.body)
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{Protocol: test.protocol, BaseURL: upstream.URL})
			var frames []provider.Frame
			result, err := client.Generate(t.Context(), provider.Call{}, func(frame provider.Frame) { frames = append(frames, frame) })
			if err != nil || !result.Final || len(frames) != 1 || frames[0].Text != "<summary>hello</summary>" || result.Blocks[len(result.Blocks)-1].Text != frames[0].Text || result.Usage.PromptTokens != 8 || result.Usage.CompletionTokens != 2 || result.Usage.CachedTokens != 3 || result.Usage.FirstChunkRTMS <= 0 || result.Usage.TokensPerSecond <= 0 {
				t.Fatalf("result %+v frames %+v error %v", result, frames, err)
			}
		})
	}
}

func TestStreamRetryAndCancellation(t *testing.T) {
	var requests atomic.Int32
	cancelled := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch requests.Add(1) {
		case 1:
			writeEvents(w, `{"choices":[{"delta":{"content":"retry-"}}]}`, `{"error":{"message":"overloaded"}}`)
		case 2:
			writeEvents(w, `{"choices":[{"delta":{"content":"kept","tool_calls":[{"index":2,"id":"half","function":{"name":"Read","arguments":"{"}}]}}]}`)
			w.(http.Flusher).Flush()
			<-r.Context().Done()
			close(cancelled)
		default:
			t.Error("unexpected additional transport attempt")
		}
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL, MaxRetries: 2})
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	acc := new(provider.Accumulator)
	var frames []provider.Frame
	result, err := client.Generate(ctx, provider.Call{Stream: true, Accumulator: acc}, func(frame provider.Frame) {
		frames = append(frames, frame)
		if frame.Attempt == 2 && frame.Text != "" {
			snapshot := acc.Snapshot()
			if snapshot.Attempt != 2 || snapshot.Unfinished != 1 || len(snapshot.Blocks) != 1 || snapshot.Blocks[0].Text != "kept" || snapshot.Pending[0].ID != "half" {
				t.Errorf("snapshot %+v", snapshot)
			}
			cancel()
		}
	})
	select {
	case <-cancelled:
	case <-time.After(time.Second):
		t.Fatal("upstream did not receive cancellation")
	}
	if !errors.Is(err, context.Canceled) || result.Final || result.Attempt != 2 || len(result.Blocks) != 1 || result.Blocks[0].Type != conversation.BlockText || result.Blocks[0].Text != "kept" || len(frames) != 3 || frames[1].Retry.Exhausted || provider.ErrorClass(frames[1].Retry.Err) != "stream_error" {
		t.Fatalf("result %+v, frames %+v, err %v", result, frames, err)
	}
}

func TestTimeoutPhasesAndHTTPError(t *testing.T) {
	for _, test := range []struct {
		class    string
		stream   bool
		response func(http.ResponseWriter, *http.Request)
		tries    int32
	}{
		{"header_timeout", true, func(w http.ResponseWriter, r *http.Request) { <-r.Context().Done() }, 2},
		{"stream_idle", true, func(w http.ResponseWriter, r *http.Request) {
			fmt.Fprint(w, ": ping\ndata: partial")
			w.(http.Flusher).Flush()
			<-r.Context().Done()
		}, 1},
		{"total_timeout", false, func(w http.ResponseWriter, r *http.Request) {
			fmt.Fprint(w, `{"choices":`)
			w.(http.Flusher).Flush()
			<-r.Context().Done()
		}, 1},
		{"http_429", true, func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(http.StatusTooManyRequests)
			fmt.Fprint(w, strings.Repeat("图", 1001))
		}, 2},
	} {
		t.Run(test.class, func(t *testing.T) {
			var requests atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests.Add(1)
				io.Copy(io.Discard, r.Body)
				test.response(w, r)
			}))
			defer upstream.Close()
			cfg := provider.Config{BaseURL: upstream.URL, TimeoutFirstChunk: time.Second, StreamIdleTimeout: 70 * time.Millisecond, TimeoutTotal: 70 * time.Millisecond, MaxRetries: int(test.tries) - 1}
			if test.class == "header_timeout" {
				cfg.TimeoutFirstChunk = 70 * time.Millisecond
			}
			client := newClient(t, cfg)
			var retries []int
			result, err := client.Generate(t.Context(), provider.Call{Stream: test.stream}, func(frame provider.Frame) {
				if frame.Retry == nil || frame.Retry.Stage != "transport" || frame.Retry.Exhausted != (frame.Attempt == int(test.tries)) || provider.ErrorClass(frame.Retry.Err) != test.class {
					t.Errorf("frame %+v", frame)
				}
				retries = append(retries, frame.Attempt)
			})
			if provider.ErrorClass(err) != test.class || result.Final || requests.Load() != test.tries || len(retries) != int(test.tries) || retries[len(retries)-1] != int(test.tries) {
				t.Fatalf("result %+v, requests=%d, retries=%v, err=%v", result, requests.Load(), retries, err)
			}
			if test.class == "http_429" {
				var upstream *provider.HTTPError
				if !errors.As(err, &upstream) || upstream.URL == "" || strings.Count(upstream.Body, "图") != 1001 || strings.Count(err.Error(), "图") != 1000 {
					t.Fatalf("unexpected upstream error %v", err)
				}
			} else {
				var timeout *provider.TimeoutError
				if !errors.As(err, &timeout) || !timeout.Timeout() || !errors.Is(err, context.DeadlineExceeded) {
					t.Fatalf("timeout classification lost: %v", err)
				}
				phase := map[string]string{"header_timeout": "response header", "stream_idle": "SSE line", "total_timeout": "request timeout"}
				want := phase[test.class]
				if want == "" {
					t.Fatalf("missing timeout phase expectation for %s", test.class)
				}
				if !strings.Contains(err.Error(), want) {
					t.Errorf("missing %s context: %v", test.class, err)
				}
			}
		})
	}
}

func TestEmptyAuthoritativeArray(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		writeEvents(w, `{"type":"message_stop"}`)
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{Protocol: provider.Anthropic, BaseURL: upstream.URL})
	var got []conversation.Block
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, func(frame provider.Frame) { got = frame.Blocks })
	if err != nil || !result.Final || got == nil || !reflect.DeepEqual(got, []conversation.Block{}) || result.Blocks == nil {
		t.Fatalf("result %+v, frame blocks %#v, err %v", result, got, err)
	}
}

func TestOpenAIOnlyDecodesFirstChoice(t *testing.T) {
	for _, test := range []struct {
		name   string
		stream bool
		body   string
		text   string
		failed bool
	}{
		{"stream with heterogeneous second choice", true, `{"choices":[{"delta":{"content":"keep"}},{"delta":{"content":[]}}]}`, "keep", false},
		{"stream with invalid first choice", true, `{"choices":[{"delta":{"content":[]}},{"delta":{"content":"discard"}}]}`, "", false},
		{"sync with heterogeneous second choice", false, `{"choices":[{"message":{"content":"keep"}},{"message":{"content":[]}}]}`, "keep", false},
		{"sync with invalid first choice", false, `{"choices":[{"message":{"content":[]}},{"message":{"content":"discard"}}]}`, "", true},
	} {
		t.Run(test.name, func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if test.stream {
					writeEvents(w, test.body, "[DONE]")
				} else {
					fmt.Fprint(w, test.body)
				}
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{BaseURL: upstream.URL})
			result, err := client.Generate(t.Context(), provider.Call{Stream: test.stream}, nil)
			if (err != nil) != test.failed || result.Final == test.failed {
				t.Fatalf("result %+v error %v", result, err)
			}
			if test.text == "" && len(result.Blocks) != 0 || test.text != "" && (len(result.Blocks) != 1 || result.Blocks[0].Text != test.text) {
				t.Fatalf("blocks %+v", result.Blocks)
			}
		})
	}
}

func TestOnResponseObservesSuccessBeforeBodyOnEveryAttempt(t *testing.T) {
	type correlationKey struct{}
	for _, stream := range []bool{false, true} {
		t.Run(fmt.Sprint(stream), func(t *testing.T) {
			var requests atomic.Int32
			header := make(chan struct{}, 3)
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				request := requests.Add(1)
				if request == 1 {
					http.Error(w, "unavailable", http.StatusServiceUnavailable)
					return
				}
				w.WriteHeader(http.StatusOK)
				w.(http.Flusher).Flush()
				select {
				case <-header:
				case <-r.Context().Done():
					return
				}
				if request == 2 {
					if stream {
						writeEvents(w, `{"type":"error","error":{"message":"retry"}}`)
					} else {
						fmt.Fprint(w, "invalid JSON")
					}
					return
				}
				if stream {
					writeEvents(w, `{"type":"message_stop"}`)
				} else {
					fmt.Fprint(w, `{"content":[{"type":"text","text":"done"}]}`)
				}
			}))
			defer upstream.Close()
			var observed []int32
			client := newClient(t, provider.Config{
				Protocol: provider.Anthropic, BaseURL: upstream.URL, MaxRetries: 2,
				TimeoutTotal: time.Second, StreamIdleTimeout: time.Second,
				OnResponse: func(ctx context.Context, protocol provider.Protocol, streaming bool) {
					if ctx.Value(correlationKey{}) != "session/request" || protocol != provider.Anthropic || streaming != stream {
						t.Errorf("observation context, protocol, or mode mismatch")
					}
					observed = append(observed, requests.Load())
					header <- struct{}{}
				},
			})
			ctx := context.WithValue(t.Context(), correlationKey{}, "session/request")
			result, err := client.Generate(ctx, provider.Call{Stream: stream}, nil)
			if err != nil || !result.Final || !reflect.DeepEqual(observed, []int32{2, 3}) {
				t.Fatalf("result %+v observed %v error %v", result, observed, err)
			}
		})
	}
}
