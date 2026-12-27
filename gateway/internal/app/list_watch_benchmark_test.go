package app

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func BenchmarkSessionListWatch(b *testing.B) {
	for _, size := range []int{1, 8} {
		b.Run(fmt.Sprintf("rows=%d", size), func(b *testing.B) {
			benchmarkSessionListWatch(b, size)
		})
	}
}

func benchmarkSessionListWatch(b *testing.B, size int) {
	const sessionCount = 2048
	base := b.TempDir()
	root := filepath.Join(base, "sessions")
	store, err := storage.NewFile(root)
	if err != nil {
		b.Fatal(err)
	}
	for i := range sessionCount {
		id := fmt.Sprintf("session-%04d", i)
		dir := filepath.Join(root, id)
		if err := os.MkdirAll(dir, 0o700); err != nil {
			b.Fatal(err)
		}
		metadata, err := json.Marshal(storage.Metadata{SessionName: &id})
		if err != nil {
			b.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "metadata.json"), metadata, 0o600); err != nil {
			b.Fatal(err)
		}
	}
	dir, err := os.Open(root)
	if err != nil {
		b.Fatal(err)
	}
	names, err := dir.Readdirnames(-1)
	_ = dir.Close()
	if err != nil || len(names) != sessionCount {
		b.Fatalf("fixture directory has %d entries: %v", len(names), err)
	}
	// Use the tail of filesystem enumeration for hits on both implementations.
	ids := names[len(names)-size:]
	config, problems := settings.Validate(coverageFields{
		"providers": []any{coverageFields{
			"name": "fixture", "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture",
			"models": []any{coverageFields{"name": "fixture"}},
		}},
		"agents": []any{coverageFields{"name": "default", "model": "fixture"}},
	})
	if config == nil {
		b.Fatalf("list fixture settings: %v", problems)
	}
	service := session.NewService(b.Context(), session.Options{File: store, Config: func() *settings.Config { return config }})
	wire := httpapi.New(httpapi.Options{SessionList: &sessionTransport{service: service}})
	server := httptest.NewServer(wire)
	b.Cleanup(func() {
		wire.Close()
		wire.WaitListFlushes()
		server.Close()
		if err := service.Close(context.Background()); err != nil {
			b.Error(err)
		}
	})

	snapshot, socket := subscribeListBenchmark(b, server.URL)
	if len(snapshot.Sessions) != sessionCount || snapshot.Generation != 1 || snapshot.Seq != 0 {
		b.Fatalf("unexpected subscription snapshot: %d rows, generation %d, seq %d", len(snapshot.Sessions), snapshot.Generation, snapshot.Seq)
	}
	upserts, deletes := make([]time.Duration, 0, b.N/2), make([]time.Duration, 0, (b.N+1)/2)
	b.StopTimer()
	b.ResetTimer()
	for i := range b.N {
		deleting := i%2 == 0
		for _, id := range ids {
			from, to := filepath.Join(root, id), filepath.Join(base, id)
			if !deleting {
				from, to = to, from
			}
			if err := os.Rename(from, to); err != nil {
				b.Fatal(err)
			}
		}
		if err := socket.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
			b.Fatal(err)
		}
		b.StartTimer()
		start := time.Now()
		for _, id := range ids {
			wire.SessionChanged(id)
		}
		kind, data, err := socket.ReadMessage()
		elapsed := time.Since(start)
		b.StopTimer()

		var frame httpapi.SessionListChanged
		if err != nil || kind != websocket.TextMessage {
			b.Fatalf("change frame: kind=%d error=%v", kind, err)
		}
		if err := json.Unmarshal(data, &frame); err != nil {
			b.Fatal(err)
		}
		if frame.Type != "session_list_changed" || frame.Generation != snapshot.Generation || frame.Seq != int64(i+1) || frame.ArchiveChanged {
			b.Fatalf("unexpected change frame: %s", data)
		}
		if deleting {
			if len(frame.Upsert) != 0 || !slices.Equal(frame.Remove, ids) {
				b.Fatalf("change should remove %v: %s", ids, data)
			}
			deletes = append(deletes, elapsed)
			continue
		}
		if len(frame.Remove) != 0 || len(frame.Upsert) != len(ids) {
			b.Fatalf("change should upsert %v: %s", ids, data)
		}
		for j, row := range frame.Upsert {
			if row.ID != ids[j] || row.Name == nil || *row.Name != ids[j] || row.Status != "inactive" {
				b.Fatalf("unexpected upsert for %q: %s", ids[j], data)
			}
		}
		upserts = append(upserts, elapsed)
	}
	reportListWatchLatency(b, "upsert", upserts)
	reportListWatchLatency(b, "delete", deletes)
}

func subscribeListBenchmark(b *testing.B, url string) (httpapi.SessionListSnapshot, *websocket.Conn) {
	b.Helper()
	dialer := websocket.Dialer{HandshakeTimeout: 5 * time.Second}
	socket, response, err := dialer.DialContext(b.Context(), "ws"+strings.TrimPrefix(url, "http")+"/ws?client_id=bench-list", nil)
	if err != nil {
		if response != nil {
			_ = response.Body.Close()
		}
		b.Fatal(err)
	}
	b.Cleanup(func() { _ = socket.Close() })
	if err := socket.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
		b.Fatal(err)
	}
	var hello httpapi.ConnectResponse
	if err := socket.ReadJSON(&hello); err != nil || hello.Type != "connected" || hello.ClientID != "bench-list" || hello.SessionListWatch != 1 {
		b.Fatalf("list watch handshake: %+v, %v", hello, err)
	}
	body := fmt.Sprintf(`{"generation":1,"token":%q}`, hello.SessionListToken)
	request, err := http.NewRequestWithContext(b.Context(), http.MethodPost, url+"/api/session/list/subscribe", strings.NewReader(body))
	if err != nil {
		b.Fatal(err)
	}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("X-Client-Id", hello.ClientID)
	client := &http.Client{Timeout: 10 * time.Second}
	response, err = client.Do(request)
	if err != nil {
		b.Fatal(err)
	}
	defer response.Body.Close()
	var snapshot httpapi.SessionListSnapshot
	if response.StatusCode != http.StatusOK {
		b.Fatalf("list subscription status: %v", response.Status)
	}
	if err := json.NewDecoder(response.Body).Decode(&snapshot); err != nil {
		b.Fatal(err)
	}
	return snapshot, socket
}

func reportListWatchLatency(b *testing.B, name string, samples []time.Duration) {
	if len(samples) == 0 {
		return
	}
	slices.Sort(samples)
	for _, percentile := range []int{50, 95} {
		index := (len(samples)*percentile+99)/100 - 1
		b.ReportMetric(float64(samples[index])/float64(time.Millisecond), fmt.Sprintf("%s-p%d-ms", name, percentile))
	}
}
