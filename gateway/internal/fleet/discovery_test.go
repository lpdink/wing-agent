package fleet

import (
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"testing"
)

var quietLog = slog.New(slog.NewTextHandler(io.Discard, nil))

func writeTestFile(t *testing.T, file, content string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(file), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestDiscoveryConditionalIncludesAndPrecedence(t *testing.T) {
	root := t.TempDir()
	file := filepath.Join(root, "config")
	included := filepath.Join(root, "parts", "hosts with spaces")
	t.Setenv("FLEET_TEST_INCLUDE", included)
	writeTestFile(t, included, `Host dev stage !blocked local test-* host[1]
  HostName = %h.example
  User "build # user" # inline comment
  Include parts/cycle
`)
	writeTestFile(t, filepath.Join(root, "parts", "cycle"), "Include config\nUser late\n")
	writeTestFile(t, filepath.Join(root, "parts", "hidden"), "Host hidden\nHostName hidden.example\n")
	writeTestFile(t, file, `Include "${FLEET_TEST_INCLUDE}"
Include "${FLEET_TEST_NOT_SET}"
Include "unterminated
Match exec "never run this"
  HostName dynamic.example
  Include parts/hidden
Match originalhost other user custom
  HostName static.example
Host dev user-only override other hidden
  User late
Host *
  User fallback
`)
	config := Config{
		Include: []string{"d[e!]v", "other", "override", "hidden", "user-only", "local", "stage"},
		Exclude: []string{"st[!o]ge"}, RemotePort: 32523,
		Hosts: map[string]HostConfig{
			"override": {Hostname: "overridden", User: "custom", Port: 9000},
			"other":    {User: "custom"},
			"absent":   {Hostname: "absent.example"},
		},
	}
	hosts := discoverHosts(file, config, quietLog)
	if len(hosts) != 3 {
		t.Fatalf("discovered %v", hosts)
	}
	if h := hosts["dev"]; h.hostname != "dev.example" || h.user != "build # user" || h.port != 32523 {
		t.Fatalf("dev = %+v", h)
	}
	if h := hosts["override"]; h.hostname != "overridden" || h.user != "custom" || h.port != 9000 {
		t.Fatalf("override = %+v", h)
	}
	if h := hosts["other"]; h.hostname != "static.example" || h.user != "custom" || h.port != 32523 {
		t.Fatalf("other = %+v", h)
	}
}

func TestDiscoveryRevisionTracksOnlyEffectiveOptions(t *testing.T) {
	file := filepath.Join(t.TempDir(), "config")
	base := "Host *\n User first\nHost DEV\n HostName %h.example\nHost dev\n User last\n"
	writeTestFile(t, file, base+"Host unrelated\n Port 2222\n")
	initial := discoverHosts(file, Config{}, quietLog)
	writeTestFile(t, file, base+"Host unrelated\n Port 2299\n")
	changed := discoverHosts(file, Config{}, quietLog)
	if initial["dev"] != changed["dev"] || initial["DEV"] != changed["DEV"] || len(initial) != 2 {
		t.Fatal("unrelated options affected discovery")
	}
	writeTestFile(t, file, "Port 2200\n"+base)
	moved := discoverHosts(file, Config{}, quietLog)
	if moved["DEV"].hostname != "DEV.example" || moved["dev"].hostname != "dev.example" || moved["dev"].user != "first" || moved["dev"].sshRevision == initial["dev"].sshRevision {
		t.Fatal("global SSH option change was missed")
	}
}

func TestDiscoveryMatchesEffectiveHostAndLocalIdentity(t *testing.T) {
	t.Setenv("LOGNAME", "Builder")
	root := t.TempDir()
	file := filepath.Join(root, "config")
	writeTestFile(t, file, `Include team\ hosts
Host * !dev-b
  Tag Build
Match final
  User deferred
Match host *.example localuser Builder tagged Build user Builder
  User "domain\builder"
Match all
  User fallback
`)
	writeTestFile(t, filepath.Join(root, "team hosts"), `Host dev-a
  HostName %h.example
Host dev-b
  HostName %h.example
Host dev-c
  HostName %h.other
`)
	hosts := discoverHosts(file, Config{Include: []string{"dev[-.]*"}}, quietLog)
	if len(hosts) != 3 || hosts["dev-a"].user != `domain\builder` ||
		hosts["dev-b"].user != "fallback" || hosts["dev-c"].user != "fallback" {
		t.Fatalf("static Match ignored effective host, tag or local identity: %+v", hosts)
	}
}
