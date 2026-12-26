package app

import (
	"context"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestMemoryIndexJobUsesConfirmedSnapshot(t *testing.T) {
	root := t.TempDir()
	path := filepath.Join(root, "source", "history.jsonl")
	if err := os.Mkdir(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	one := `{"role":"user","uuid":"first","content":"--confirmed-toolbox"}` + "\n"
	two := `{"role":"user","uuid":"second","content":"--unconfirmed-toolbox"}` + "\n"
	if err := os.WriteFile(path, []byte(one+two), 0o600); err != nil {
		t.Fatal(err)
	}
	deps := Dependencies{SessionsPath: root, Logger: slog.Default(), Metrics: &gatewayMetrics{registry: metrics.New(metrics.Options{})}}
	library := memory.New(filepath.Join(t.TempDir(), "memory.db"), nil)
	defer library.Close()
	ctx, cancel := context.WithCancel(t.Context())
	done := make(chan struct{})
	go func() {
		defer close(done)
		runMemoryIndex(ctx, deps, library, func(_ context.Context, id string) (*os.File, int64, bool, error) {
			if id != "source" {
				return nil, 0, false, nil
			}
			f, err := os.Open(path)
			return f, int64(len(one)), false, err
		})
	}()
	defer func() { cancel(); <-done }()
	deadline := time.After(5 * time.Second)
	tick := time.NewTicker(10 * time.Millisecond)
	defer tick.Stop()
	for {
		page, err := library.Browse(t.Context(), memory.Browse{Text: new("--confirmed-toolbox")})
		if err != nil {
			t.Fatal(err)
		}
		if len(page.Items) == 1 {
			break
		}
		select {
		case <-deadline:
			t.Fatal("confirmed history was not indexed")
		case <-tick.C:
		}
	}
	page, err := library.Browse(t.Context(), memory.Browse{Text: new("--unconfirmed-toolbox")})
	if err != nil || len(page.Items) != 0 {
		t.Fatalf("unconfirmed history: %+v %v", page, err)
	}
}

func TestMemoryDreamPersistsFrozenOrigin(t *testing.T) {
	library := memory.New(filepath.Join(t.TempDir(), "memory.db"), nil)
	defer library.Close()
	registry := metrics.New(metrics.Options{})
	dreamer := memory.NewDreamer(library, slog.Default(), observeDreamNotes(registry))
	request := session.DreamRequest{SessionID: "source", Workspace: "/source", MessageUUID: "first", RequestID: "one", Count: 6}
	var savedNotice string
	notice := func(level, message string) {
		if level == "info" {
			savedNotice = message
		}
	}
	generate := func(_ context.Context, prompt string) (session.AsideResult, error) {
		if !strings.Contains(prompt, "最后约 6 次助手回复") {
			t.Fatalf("Dream prompt: %s", prompt)
		}
		return session.AsideResult{Model: "model", Content: `[{"summary":"policy","content":"proof"}]`, StopReason: new("stop")}, nil
	}
	outcome := runMemoryDream(dreamer)(t.Context(), request, generate, notice)
	if outcome != "saved" || savedNotice != "记忆整理已保存 1 条。" {
		t.Fatalf("%s: %s", outcome, savedNotice)
	}
	page, err := library.Browse(t.Context(), memory.Browse{Sources: []string{memory.Dream}})
	if err != nil || len(page.Items) != 1 || page.Items[0].MessageUUID == nil || *page.Items[0].MessageUUID != "first" {
		t.Fatalf("Dream receipt: %+v %v", page, err)
	}
}
