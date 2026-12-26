package provider

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
)

func TestCallOnResponsePrecedesStreamingBody(t *testing.T) {
	type requestKey struct{}
	responseObserved := make(chan struct{})
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		if requests.Add(1) == 1 {
			http.Error(w, "retry this request", http.StatusServiceUnavailable)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.(http.Flusher).Flush()
		select {
		case <-responseObserved:
			fmt.Fprint(w, "data: {\"choices\":[{\"delta\":{\"content\":\"first token\"}}]}\n\ndata: [DONE]\n\n")
		case <-req.Context().Done():
		}
	}))
	defer upstream.Close()
	client, err := New(Config{BaseURL: upstream.URL, MaxRetries: 1})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	ctx, cancel := context.WithTimeout(context.WithValue(t.Context(), requestKey{}, "main turn"), 5*time.Second)
	defer cancel()
	callbacks := 0
	result, err := client.Generate(ctx, Call{Model: "test", Stream: true, OnResponse: func(ctx context.Context) {
		callbacks++
		if callbacks != 1 || requests.Load() != 2 || ctx.Value(requestKey{}) != "main turn" {
			t.Errorf("unexpected response observation on request %d, callback %d, context %v", requests.Load(), callbacks, ctx.Value(requestKey{}))
			return
		}
		close(responseObserved)
	}}, func(frame Frame) {
		if frame.Text != "" && callbacks != 1 {
			t.Errorf("body arrived before the successful response callback: %+v", frame)
		}
	})
	if err != nil || !result.Final || callbacks != 1 || len(result.Blocks) != 1 || result.Blocks[0].Text != "first token" {
		t.Fatalf("response callback did not release the streaming body: %+v, callbacks %d, error %v", result, callbacks, err)
	}
}
