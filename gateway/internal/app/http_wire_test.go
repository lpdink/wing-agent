package app

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// go -C gateway test ./internal/app -run '^TestHTTPWireFixtures$' -count=1 -update-http-wire
var httpWireUpdate = flag.Bool("update-http-wire", false, "regenerate current Rust HTTP fixtures")

// Frozen blobs from 3969411147d84ad89946a90a1cc1a3e16a94dc95. The two draft files
// were Rust test vectors in #343. The other seven were checked by the release's
// test_wire_contract_fixtures.py against the Python serializer.
var httpWireRelease = map[string]string{
	"memory_settings_wire.json": "8d908563a1013ce9c7a4ad7f85973edf91c80f5e144d144d80baf26cb5b63d56",
	"aside_response_wire.json":  "e5a7e4509e6674348e1e369d631361ccbf1e400c6c853a606a0b852ca9ceeb9b",
	"draft_requests_v2.json":    "c39127bbffdb8e020ebcd1a28e1e168fa4400f80ac1a7262ba3c58dbb9a95d1d",
	"memory_wire.json":          "aa5418e7dfa36c2b6bdb3e812f0825d5fb31b97f4d771d9cdcce2946ae6fda87",
	"resolved_agent_v2.json":    "228d7dbdb1ee3ce2ba2cb77b842153f6ab2a29856a56d25c79e9bdf0bb5b8e8b",
	"session_create_wire.json":  "2f2b3a89d15ae08708f05c8fb9f536dd18308656bb713b1ad2ad0068981559cb",
	"session_info_wire.json":    "7628a11f48dd4987707eeb6de96ea50041a1a284d2c94362b025cdbeaf77c054",
	"session_list_wire.json":    "e3aa838b6b394379b59f826a362c51692179836ffb9a0c30e8e02a716f7c1bba",
	"session_status_wire.json":  "db542bd8e2dbf3b77a31880b6819dea94c792341663c5b79eb9ecc829ed893c3",
}

func TestHTTPWireFixtures(t *testing.T) {
	// Read through testdata links so the Go test cache tracks the files outside
	// the gateway module, including changes made before the UTC subprocess runs.
	root, err := filepath.Abs("testdata")
	if err != nil {
		t.Fatal(err)
	}
	api, cli := filepath.Join(root, "http_wire_api"), filepath.Join(root, "http_wire_cli")
	// New HTTP cases have no corresponding release blob.
	paths := map[string]string{
		httpWireTemplateFile: filepath.Join(api, httpWireTemplateFile),
		httpWireNumbersFile:  filepath.Join(api, httpWireNumbersFile),
		httpWireForkFile:     filepath.Join(api, httpWireForkFile),
	}
	for name, digest := range httpWireRelease {
		dir := api
		if name == "memory_settings_wire.json" {
			dir = cli
		}
		paths[name] = filepath.Join(dir, name)
		frozen, err := os.ReadFile(filepath.Join(dir, "v010", name))
		if err != nil {
			t.Fatal(err)
		}
		if got := fmt.Sprintf("%x", sha256.Sum256(frozen)); got != digest {
			t.Fatalf("changed 0.10.0 fixture %s: got %s, want %s", name, got, digest)
		}
	}
	for _, dir := range []string{api, cli} {
		for _, version := range []string{"", "v010"} {
			path := filepath.Join(dir, version)
			files, err := os.ReadDir(path)
			if err != nil {
				t.Fatal(err)
			}
			for _, file := range files {
				name := file.Name()
				if filepath.Ext(name) != ".json" {
					continue
				}
				if dir == cli && !strings.HasPrefix(name, "memory_settings_") {
					continue
				}
				if paths[name] != filepath.Join(dir, name) || (version == "v010" && httpWireRelease[name] == "") {
					t.Fatalf("orphan HTTP fixture %s", filepath.Join(path, name))
				}
			}
		}
	}
	// Session list sort keys interpret naive timestamps in time.Local. Isolate
	// that choice from other tests, including concurrent server goroutines.
	if os.Getenv("TZ") != "UTC" {
		exe, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		cmd := exec.CommandContext(t.Context(), exe, "-test.run=^TestHTTPWireFixtures$", fmt.Sprintf("-update-http-wire=%t", *httpWireUpdate))
		cmd.Env = append(os.Environ(), "TZ=UTC")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("UTC fixtures: %v\n%s", err, out)
		}
		return
	}
	fixtures := httpWireSessions(t)
	fixtures["memory_wire.json"] = httpWireMemory(t)
	for name := range fixtures {
		if paths[name] == "" {
			t.Fatalf("untracked HTTP producer %s", name)
		}
	}
	for name := range paths {
		if fixtures[name] == nil {
			t.Fatalf("missing Go producer for %s", name)
		}
	}
	for name, path := range paths {
		rendered, err := json.MarshalIndent(fixtures[name], "", "  ")
		if err != nil {
			t.Fatal(err)
		}
		rendered = append(rendered, '\n')
		if *httpWireUpdate {
			if err := os.WriteFile(path, rendered, 0644); err != nil {
				t.Fatal(err)
			}
			continue
		}
		got, err := os.ReadFile(path)
		if err != nil {
			t.Error(err)
		} else if !bytes.Equal(got, rendered) {
			t.Errorf("%s differs from Go HTTP output. Check the Rust mirror and regenerate with -update-http-wire", path)
		}
	}
}

// Go request decoders use nil for omitted fields. Send the sparse client
// representation, preserving explicit false, zero and empty arrays.
func httpWireRequest(t *testing.T, model any) json.RawMessage {
	t.Helper()
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(coverageJSON(t, model), &fields); err != nil {
		t.Fatal(err)
	}
	for key, value := range fields {
		if string(value) == "null" {
			delete(fields, key)
		}
		if key == "agent" {
			agent := httpWireRequest(t, value)
			if string(agent) == "{}" {
				delete(fields, key)
			} else {
				fields[key] = agent
			}
		}
	}
	return coverageJSON(t, fields)
}
