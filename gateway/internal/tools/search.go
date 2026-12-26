package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/process"
)

func runRG(ctx context.Context, cwd, tempDir string, args []string) (process.Result, error) {
	path, err := exec.LookPath("rg")
	if err != nil {
		return process.Result{}, fail("ripgrep (rg) not found. Please install ripgrep.")
	}
	result, err := process.Run(ctx, process.Command{Path: path, Args: args, Dir: cwd, Timeout: 60 * time.Second, TempDir: tempDir})
	if errors.Is(err, process.ErrTimeout) {
		return process.Result{}, fail("ripgrep command timed out")
	}
	return result, err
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
	result, err := runRG(ctx, base, inv.TempDir, rgArgs)
	if err != nil {
		return Output{}, err
	}
	stdout := strings.TrimSpace(universalNewlines(decodeUTF8(result.Stdout)))
	if result.ExitCode != 0 || stdout == "" {
		return Output{Content: "glob: no matches found"}, nil
	}
	files := strings.Split(stdout, "\n")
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
		Pattern       string `json:"pattern"`
		Path          string `json:"path"`
		Glob          string `json:"glob"`
		Mode          string `json:"output_mode"`
		IgnoreCase    bool   `json:"i"`
		HeadLimit     int    `json:"head_limit"`
		RespectIgnore bool   `json:"respect_gitignore"`
		Context       int    `json:"context"`
	}{Path: ".", Glob: "*", Mode: "files_with_matches", HeadLimit: 100, RespectIgnore: true}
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
	result, err := runRG(ctx, cwd, inv.TempDir, rgArgs)
	if err != nil {
		return Output{}, err
	}
	stdout := strings.TrimSpace(universalNewlines(decodeUTF8(result.Stdout)))
	stderr := strings.TrimSpace(universalNewlines(decodeUTF8(result.Stderr)))
	if result.ExitCode == 2 && strings.Contains(strings.ToLower(stderr), "regex") {
		return Output{}, fail("grep: invalid regex: %s", stderr)
	}
	if result.ExitCode == 1 || stdout == "" {
		return Output{Content: "grep: no matches found"}, nil
	}
	if result.ExitCode != 0 {
		return Output{}, fail("grep: error: %s", stderr)
	}
	lines := strings.Split(stdout, "\n")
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
	if len(lines) > args.HeadLimit {
		limit := args.HeadLimit
		if limit < 0 {
			limit = max(0, len(lines)+limit)
		}
		return Output{Content: strings.Join(lines[:limit], "\n") + fmt.Sprintf("\n[... truncated at %d results]", args.HeadLimit)}, nil
	}
	return Output{Content: strings.Join(lines, "\n")}, nil
}
