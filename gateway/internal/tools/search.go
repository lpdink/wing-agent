package tools

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/process"
)

const rgLineLimit = 1 << 20
const rgStderrLimit = 64 << 10

type rgOutput struct {
	lines     []string
	stderr    string
	code      int
	truncated bool
}

func runRG(ctx context.Context, cwd string, args []string, limit int) (rgOutput, error) {
	path, err := exec.LookPath("rg")
	if err != nil {
		return rgOutput{}, fail("ripgrep (rg) not found. Please install ripgrep.")
	}
	runCtx, stop := context.WithCancel(ctx)
	defer stop()
	stdout := rgLines{limit: limit, stop: stop}
	var stderr rgTail
	result, err := process.Run(runCtx, process.Command{Path: path, Args: args, Dir: cwd,
		Timeout: 60 * time.Second, Stdout: &stdout, Stderr: &stderr})
	if ctx.Err() != nil {
		return rgOutput{}, ctx.Err()
	}
	if stdout.tooLong {
		return rgOutput{}, fail("ripgrep output line exceeded %d bytes", rgLineLimit)
	}
	if errors.Is(err, process.ErrTimeout) {
		return rgOutput{}, fail("ripgrep command timed out")
	}
	if err != nil && !(stdout.truncated && errors.Is(err, context.Canceled)) {
		return rgOutput{}, err
	}
	if !stdout.truncated && len(stdout.pending) > 0 {
		stdout.addLine(stdout.pending)
	}
	return rgOutput{lines: stdout.lines, stderr: strings.TrimSpace(decodeUTF8(stderr.data)),
		code: result.ExitCode, truncated: stdout.truncated}, nil
}

type rgLines struct {
	lines              []string
	pending            []byte
	stop               context.CancelFunc
	limit              int
	truncated, tooLong bool
}

func (w *rgLines) Write(p []byte) (int, error) {
	length := len(p)
	for len(p) > 0 && !w.truncated && !w.tooLong {
		line, rest, ended := bytes.Cut(p, []byte{'\n'})
		if len(w.pending)+len(line) > rgLineLimit {
			w.tooLong = true
			w.stop()
			break
		}
		if len(w.pending) != 0 || !ended {
			w.pending = append(w.pending, line...)
			line = w.pending
		}
		if ended {
			w.addLine(line)
			w.pending = w.pending[:0]
		}
		p = rest
	}
	return length, nil
}

func (w *rgLines) addLine(data []byte) {
	data = bytes.TrimRight(data, "\r")
	if len(data) == 0 {
		return
	}
	if w.limit >= 0 && len(w.lines) == w.limit {
		w.truncated = true
		w.stop()
		return
	}
	w.lines = append(w.lines, decodeUTF8(data))
}

type rgTail struct{ data []byte }

func (w *rgTail) Write(data []byte) (int, error) {
	n := len(data)
	if n >= rgStderrLimit {
		w.data = append(w.data[:0], data[n-rgStderrLimit:]...)
		return n, nil
	}
	if excess := len(w.data) + n - rgStderrLimit; excess > 0 {
		w.data = w.data[:copy(w.data, w.data[excess:])]
	}
	w.data = append(w.data, data...)
	return n, nil
}

func (r rgOutput) diagnostic() string {
	if r.stderr != "" {
		return r.stderr
	}
	return fmt.Sprintf("ripgrep exited with status %d", r.code)
}

func globFiles(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		Pattern       string `json:"pattern"`
		Path          string `json:"path"`
		RespectIgnore bool   `json:"respect_gitignore"`
	}{Path: ".", RespectIgnore: true}
	if err := decodeArgs(raw, &args, "pattern"); err != nil {
		return Output{}, err
	}
	base := pathSpelling(resolvePath(inv.CWD, args.Path))
	if _, err := os.Stat(base); err != nil {
		if errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ENOTDIR) {
			return Output{}, fail("glob: %s: No such directory", args.Path)
		}
		return Output{}, err
	}
	rgArgs := []string{"--files", "--glob", args.Pattern, "--hidden"}
	if !args.RespectIgnore {
		rgArgs = append(rgArgs, "--no-ignore")
	}
	result, err := runRG(ctx, base, rgArgs, -1)
	if err != nil {
		return Output{}, err
	}
	if result.code != 0 && result.code != 1 {
		return Output{}, fail("glob: error: %s", result.diagnostic())
	}
	if result.code == 1 || len(result.lines) == 0 {
		return Output{Content: "glob: no matches found"}, nil
	}
	files := result.lines
	type fileTime struct {
		name  string
		mtime time.Time
	}
	byTime := make([]fileTime, 0, len(files))
	for _, file := range files {
		if err := ctx.Err(); err != nil {
			return Output{}, err
		}
		if file == "" {
			continue
		}
		if info, err := os.Stat(base + "/" + file); err == nil && info.Mode().IsRegular() {
			byTime = append(byTime, fileTime{file, info.ModTime()})
		}
	}
	slices.SortStableFunc(byTime, func(a, b fileTime) int { return b.mtime.Compare(a.mtime) })
	files = files[:0]
	for _, file := range byTime {
		files = append(files, file.name)
	}
	const maxResults = 100
	if len(files) > maxResults {
		return Output{Content: strings.Join(files[:maxResults], "\n") + fmt.Sprintf("\n[... %d more files]", len(files)-maxResults)}, nil
	}
	return Output{Content: strings.Join(files, "\n")}, nil
}

func grepFiles(ctx context.Context, inv Invocation, raw json.RawMessage) (Output, error) {
	args := struct {
		Pattern       string          `json:"pattern"`
		Path          string          `json:"path"`
		Glob          string          `json:"glob"`
		Mode          string          `json:"output_mode"`
		IgnoreCase    bool            `json:"i"`
		HeadLimit     json.RawMessage `json:"head_limit"`
		RespectIgnore bool            `json:"respect_gitignore"`
		Context       int             `json:"context"`
	}{Path: ".", Glob: "*", Mode: "files_with_matches", HeadLimit: json.RawMessage(`100`), RespectIgnore: true}
	if err := decodeArgs(raw, &args, "pattern"); err != nil {
		return Output{}, err
	}
	base := pathSpelling(resolvePath(inv.CWD, args.Path))
	info, err := os.Stat(base)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ENOTDIR) {
			return Output{}, fail("grep: %s: No such file or directory", args.Path)
		}
		return Output{}, err
	}
	singleFile := info.Mode().IsRegular()
	cwd, target := base, "."
	if singleFile {
		cwd, target = parentPath(base), filepath.Base(base)
	}
	rgArgs := []string{"--hidden"}
	if args.IgnoreCase {
		rgArgs = append(rgArgs, "-i")
	}
	if !args.RespectIgnore {
		rgArgs = append(rgArgs, "--no-ignore")
	}
	switch args.Mode {
	case "files_with_matches":
		rgArgs = append(rgArgs, "-l")
	case "count":
		rgArgs = append(rgArgs, "-c")
	case "content":
		if args.Context > 0 {
			rgArgs = append(rgArgs, fmt.Sprintf("-C%d", args.Context))
		}
		rgArgs = append(rgArgs, "-n", "--max-columns=200")
	}
	if args.Glob != "*" && info.IsDir() {
		rgArgs = append(rgArgs, "--glob", args.Glob)
	}
	searchTarget := target
	if singleFile && target == "-" {
		searchTarget = "./-"
	}
	rgArgs = append(rgArgs, "-e", args.Pattern, "--", searchTarget)
	limit, err := grepLimit(args.HeadLimit)
	if err != nil {
		return Output{}, err
	}
	result, err := runRG(ctx, cwd, rgArgs, limit)
	if err != nil {
		return Output{}, err
	}
	if result.code == 2 && strings.HasPrefix(result.stderr, "rg: regex parse error:") {
		return Output{}, fail("grep: invalid regex: %s", result.stderr)
	}
	stopped := result.truncated && result.code == -int(syscall.SIGKILL)
	if (!stopped && result.code != 0 && result.code != 1) || (stopped && result.stderr != "") {
		return Output{}, fail("grep: error: %s", result.diagnostic())
	}
	if result.code == 1 || (len(result.lines) == 0 && !result.truncated) {
		return Output{Content: "grep: no matches found"}, nil
	}
	lines := result.lines
	marker := fmt.Sprintf("\n[... truncated at %d results]", limit)
	if len(lines) == 0 {
		return Output{Content: marker}, nil
	}
	switch args.Mode {
	case "count":
		if singleFile {
			lines = []string{target + ": " + lines[0]}
		} else {
			for i, line := range lines {
				colon := strings.LastIndexByte(line, ':')
				if colon < 0 {
					return Output{}, fmt.Errorf("invalid ripgrep count: %q", line)
				}
				lines[i] = strings.TrimPrefix(line[:colon], "./") + ": " + line[colon+1:]
			}
		}
	case "files_with_matches":
		for i, line := range lines {
			lines[i] = strings.TrimPrefix(line, "./")
		}
	default:
		for i, line := range lines {
			if singleFile {
				lines[i] = target + ":" + line
			} else {
				lines[i] = strings.TrimPrefix(line, "./")
			}
		}
	}
	text := strings.Join(lines, "\n")
	if result.truncated {
		text += marker
	}
	return Output{Content: text}, nil
}

func grepLimit(raw json.RawMessage) (int, error) {
	value := string(raw)
	switch value {
	case "true":
		return 1, nil
	case "false":
		return 0, nil
	case "null":
		value = "None"
	default:
		n, err := strconv.Atoi(value)
		if err == nil || errors.Is(err, strconv.ErrRange) {
			return max(n, 0), nil
		}
		var text string
		if json.Unmarshal(raw, &text) == nil {
			value = displayRepr(text)
		}
	}
	return 0, fail("grep: head_limit must be an integer, got %s", value)
}
