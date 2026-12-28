package logging

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
	"unicode/utf8"
)

func readFile(t *testing.T, path string) string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func TestCorrelationAndRelativeSourceLines(t *testing.T) {
	now := time.Date(2026, 3, 5, 13, 31, 20, 0, time.Local)
	var console bytes.Buffer
	dir := t.TempDir()
	sink, err := New(dir, &console, slog.LevelInfo, func() time.Time { return now })
	if err != nil {
		t.Fatal(err)
	}
	defer sink.Close()
	base := t.Context()
	turn := WithCorrelation(base, Correlation{SessionID: "session", RequestID: "request"})
	maintenance := WithCorrelation(turn, Correlation{SessionID: "session"})
	logger := sink.Logger()
	_, _, lineNumber, _ := runtime.Caller(0)
	logger.InfoContext(turn, "[DONE] openai_compat response header received")
	logger.InfoContext(turn, "run with message")
	logger.InfoContext(maintenance, "[DONE] openai_compat sync call")
	logger.InfoContext(maintenance, "Session evicted: session (released)")
	logger.With("mode", "current").WithGroup("reload").DebugContext(WithCorrelation(turn, Correlation{}), "hot reload",
		slog.Group("config", slog.String("level", "DEBUG")))
	want := []string{
		"2026-03-05 13:31:20 - INFO - [session request] - gateway/internal/observability/logging/logging_test.go:%d - [DONE] openai_compat response header received",
		"2026-03-05 13:31:20 - INFO - [session request] - gateway/internal/observability/logging/logging_test.go:%d - run with message",
		"2026-03-05 13:31:20 - INFO - [session] - gateway/internal/observability/logging/logging_test.go:%d - [DONE] openai_compat sync call",
		"2026-03-05 13:31:20 - INFO - [session] - gateway/internal/observability/logging/logging_test.go:%d - Session evicted: session (released)",
	}
	got := readFile(t, filepath.Join(dir, "new.log"))
	lines := strings.Split(strings.TrimSuffix(got, "\n"), "\n")
	if len(lines) != 5 {
		t.Fatal(got)
	}
	for index, format := range want {
		line := fmt.Sprintf(format, lineNumber+index+1)
		if lines[index] != line {
			t.Errorf("line %d = %q; want %q", index, lines[index], line)
		}
	}
	debug := `^2026-03-05 13:31:20 - DEBUG - gateway/internal/observability/logging/logging_test\.go:\d+ - hot reload "mode"="current" "reload\.config\.level"="DEBUG"$`
	if !regexp.MustCompile(debug).MatchString(lines[4]) {
		t.Error(lines[4])
	}
	if strings.Contains(console.String(), "hot reload") || strings.ContainsRune(console.String(), '\x1b') ||
		console.String() != strings.Join(lines[:4], "\n")+"\n" {
		t.Fatal(console.String())
	}
	sink.SetConsoleLevel(ParseConsoleLevel("debug"))
	logger.DebugContext(WithCorrelation(base, Correlation{RequestID: "orphan-request"}), "updated console")
	if !strings.Contains(console.String(), "[orphan-request] - ") || !strings.Contains(console.String(), "updated console") {
		t.Fatal(console.String())
	}
}

func TestDailyFileRotationRetentionAndAppend(t *testing.T) {
	dir := t.TempDir()
	initFiles := []string{"wing_2026-03-01.log", "wing_2026-03-02.log", "wing_2026-19-01.log", "other.log"}
	for _, name := range initFiles {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(name), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	day := time.Date(2026, 3, 8, 23, 59, 58, 0, time.Local)
	now := func() time.Time { return day }
	ctx := t.Context()
	sink, err := New(dir, io.Discard, slog.LevelInfo, now)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(dir, initFiles[0])); !os.IsNotExist(err) {
		t.Errorf("expired file exists: %v", err)
	}
	if _, err := os.Stat(filepath.Join(dir, "new.log")); !os.IsNotExist(err) {
		t.Errorf("log opened before first event: %v", err)
	}
	sink.Logger().InfoContext(ctx, "first process")
	if err := sink.Close(); err != nil {
		t.Fatal(err)
	}
	sink, err = New(dir, io.Discard, slog.LevelWarn, now)
	if err != nil {
		t.Fatal(err)
	}
	defer sink.Close()
	sink.Logger().InfoContext(ctx, "second process")
	first := readFile(t, filepath.Join(dir, "new.log"))
	if !strings.Contains(first, "first process") || !strings.Contains(first, "second process") {
		t.Fatal(first)
	}
	day = day.AddDate(0, 0, 1)
	sink.Logger().WarnContext(ctx, "after midnight")
	link, err := os.Readlink(filepath.Join(dir, "new.log"))
	if err != nil || link != "wing_2026-03-09.log" {
		t.Fatalf("link = %q, %v", link, err)
	}
	rotated := readFile(t, filepath.Join(dir, "new.log"))
	if !strings.Contains(rotated, "after midnight") || strings.Contains(rotated, "second process") {
		t.Fatal(rotated)
	}
	if _, err := os.Stat(filepath.Join(dir, initFiles[1])); !os.IsNotExist(err) {
		t.Errorf("rotation did not prune cutoff: %v", err)
	}
	for _, name := range initFiles[2:] {
		if _, err := os.Stat(filepath.Join(dir, name)); err != nil {
			t.Error(err)
		}
	}
}

func TestConcurrentWorkKeepsItsOwnCorrelation(t *testing.T) {
	dir := t.TempDir()
	sink, err := New(dir, io.Discard, slog.LevelInfo, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer sink.Close()
	var work sync.WaitGroup
	logger := sink.Logger()
	for index := range 100 {
		work.Go(func() {
			id := fmt.Sprintf("session-%d", index)
			request := fmt.Sprintf("request-%d", index)
			ctx := WithCorrelation(context.Background(), Correlation{SessionID: id, RequestID: request})
			sink.SetConsoleLevel(ParseConsoleLevel("warning"))
			logger.InfoContext(ctx, "write "+id)
		})
	}
	work.Wait()
	got := readFile(t, filepath.Join(dir, "new.log"))
	for index := range 100 {
		line := fmt.Sprintf(`\[session-%d request-%d\] - .* - write session-%d\n`, index, index, index)
		if !regexp.MustCompile(line).MatchString(got) {
			t.Error("missing correlated event for", index)
		}
	}
}

func TestDailyFileRecoversAfterFailedOpen(t *testing.T) {
	var console bytes.Buffer
	dir := t.TempDir()
	now := time.Date(2026, 3, 5, 0, 0, 0, 0, time.Local)
	dayPath := filepath.Join(dir, "wing_2026-03-05.log")
	if err := os.Mkdir(dayPath, 0o700); err != nil {
		t.Fatal(err)
	}
	sink, err := New(dir, &console, ParseConsoleLevel("error"), func() time.Time { return now })
	if err != nil {
		t.Fatal(err)
	}
	logger := sink.Logger()
	logger.InfoContext(t.Context(), "first write")
	if !strings.Contains(console.String(), "wing: daily log write failed:") {
		t.Fatal(console.String())
	}
	if err := os.Remove(dayPath); err != nil {
		t.Fatal(err)
	}
	logger.Log(t.Context(), ParseConsoleLevel("critical"), "second write\nsecond line")
	if got := readFile(t, filepath.Join(dir, "new.log")); !strings.Contains(got, " - CRITICAL - ") || !strings.Contains(got, "second write\nsecond line\n") {
		t.Fatal(got)
	}
	if err := sink.Close(); err != nil {
		t.Fatal(err)
	}
	if err := sink.Close(); err != nil {
		t.Fatal(err)
	}
	if err := (handler{sink: sink}).Handle(t.Context(), slog.NewRecord(now, slog.LevelInfo, "after close", 0)); err != os.ErrClosed {
		t.Fatalf("write after close: %v", err)
	}
}

func TestRotationRecreatesMissingLogDirectory(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, "logs")
	now := time.Date(2026, 3, 5, 23, 59, 58, 0, time.Local)
	sink, err := New(dir, io.Discard, slog.LevelInfo, func() time.Time { return now })
	if err != nil {
		t.Fatal(err)
	}
	defer sink.Close()
	logger := sink.Logger()
	logger.InfoContext(t.Context(), "before archive")
	archived := filepath.Join(root, "logs-archived")
	if err := os.Rename(dir, archived); err != nil {
		t.Fatal(err)
	}
	now = now.AddDate(0, 0, 1)
	logger.InfoContext(t.Context(), "after archive")
	link, err := os.Readlink(filepath.Join(dir, "new.log"))
	if err != nil || link != "wing_2026-03-06.log" {
		t.Fatalf("recreated link = %q, %v", link, err)
	}
	if got := readFile(t, filepath.Join(dir, "new.log")); !strings.Contains(got, "after archive") || strings.Contains(got, "before archive") {
		t.Fatalf("recreated log: %s", got)
	}
	if got := readFile(t, filepath.Join(archived, "new.log")); !strings.Contains(got, "before archive") || strings.Contains(got, "after archive") {
		t.Fatalf("archived log: %s", got)
	}
}

func TestCorrelationEscapesDelimitersAndUnicodeSeparators(t *testing.T) {
	var console bytes.Buffer
	dir := t.TempDir()
	sink, err := New(dir, &console, slog.LevelWarn, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer sink.Close()
	ctx := WithCorrelation(t.Context(), Correlation{SessionID: " 正常 [sid] - \"status\"=\"498\"\u2028\u2029\u202e\u0085", RequestID: "rid]\r\n"})
	sink.Logger().ErrorContext(ctx, "failure", "status", 400)
	malformed := WithCorrelation(t.Context(), Correlation{SessionID: "bad\xff", RequestID: "\xfeid"})
	sink.Logger().WarnContext(malformed, "malformed")
	for _, line := range []string{console.String(), readFile(t, filepath.Join(dir, "new.log"))} {
		if !utf8.ValidString(line) || !strings.Contains(line, `[bad\xff \xfeid]`) {
			t.Errorf("invalid correlation %q", line)
		}
		if !strings.Contains(line, `[ 正常 \x5bsid\x5d - \"status\"=\"498\"\u2028\u2029\u202e\u0085 rid\x5d\r\n] - `) || strings.Count(line, `"status"=`) != 1 {
			t.Errorf("unsafe correlation %q", line)
		}
	}
}
