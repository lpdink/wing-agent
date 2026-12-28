package commands

import (
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func writeCommand(t *testing.T, dir, name, text string) string {
	t.Helper()
	path := filepath.Join(dir, name)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestLoadAndExpandCommands(t *testing.T) {
	cwd := t.TempDir()
	plan := writeCommand(t, cwd, "cmds/plan.md", "---\r\nname: 'OPSX: Apply'\r\naliases: [plan, pl, yes]\r\ndescription: Plan it\r\n---\r\n/plan $ARGUMENTS\r\n")
	writeCommand(t, cwd, "cmds/subdir/review.md", "{\n\"name\": \"review\", \"aliases\": \"bad\"\n}\n\nReview.\n")
	writeCommand(t, cwd, "cmds/.hidden.md", "---\nname: hidden\n---\nNever loaded")
	writeCommand(t, cwd, "cmds/.hidden/ignored.md", "---\nname: alsohidden\n---\nNever loaded")
	writeCommand(t, cwd, "cmds/bad.md", "---\nname: [unclosed\n---\nbroken")
	registry, diagnostics, err := Load(cwd, []string{"cmds/**/*.md"})
	if err != nil || len(diagnostics) != 2 {
		t.Fatalf("load = %v, %v", diagnostics, err)
	}
	list := registry.List()
	if len(list) != 2 || list[0].Name != "OPSX:Apply" || list[1].Name != "review" || list[0].Description != "Plan it" ||
		!slices.Equal(list[0].Aliases, []string{"plan", "pl", "True"}) || list[1].Aliases == nil {
		t.Fatalf("list = %+v", list)
	}
	if encoded, err := json.Marshal(list[0]); err != nil || string(encoded) != `{"name":"OPSX:Apply","aliases":["plan","pl","True"],"description":"Plan it","params":"[args]"}` {
		t.Fatalf("command JSON = %s, %v", encoded, err)
	}
	list[0].Aliases[0] = "mutated"
	if text, err := registry.ExpandInput("//pl  a b  "); err != nil || text != " /plan a b   <user_input>a b  </user_input>" {
		t.Fatalf("expansion = %q, %v", text, err)
	}
	writeCommand(t, cwd, "cmds/plan.md", "---\nname: other\n---\nRevised $ARGUMENTS\n")
	if text, found, err := registry.Expand("plan", ""); err != nil || !found || text != "Revised " {
		t.Fatalf("reload body = %q, %t, %v", text, found, err)
	}
	if err := os.Remove(plan); err != nil {
		t.Fatal(err)
	}
	if text, err := registry.ExpandInput("/plan original"); err == nil || text != "/plan original" || !strings.Contains(err.Error(), plan) {
		t.Fatalf("deleted file = %q, %v", text, err)
	}
	if text, err := registry.ExpandInput("/not-registered keep"); err != nil || text != "/not-registered keep" {
		t.Fatalf("unregistered command = %q, %v", text, err)
	}
}

func TestAliasesAndFailedReload(t *testing.T) {
	cwd := t.TempDir()
	writeCommand(t, cwd, "first.md", "---\nname: plan\naliases: [first, alias]\n---\nfirst")
	writeCommand(t, cwd, "second.md", "---\nname: second\naliases: [plan, alias]\n---\nsecond")
	registry, diagnostics, err := Load(cwd, []string{"first.md", "second.md"})
	if err != nil || len(diagnostics) != 0 {
		t.Fatalf("load failed: %v, %v", diagnostics, err)
	}
	list := registry.List()
	if len(list) != 2 || list[0].Name != "plan" || list[1].Name != "second" ||
		!slices.Equal(list[0].Aliases, []string{"first"}) || !slices.Equal(list[1].Aliases, []string{"alias"}) {
		t.Fatalf("effective aliases list = %+v", list)
	}
	if text, err := registry.ExpandInput("/plan"); err != nil || text != "first" {
		t.Fatalf("primary command expansion = %q, %v", text, err)
	}
	if text, err := registry.ExpandInput("/alias"); err != nil || text != "second" {
		t.Fatalf("alias expansion = %q, %v", text, err)
	}
	failed, _, err := Load(cwd, []string{"first.md", "~wing-test-absent-user-103957/*.md"})
	if err == nil || len(failed.List()) != 0 {
		t.Fatalf("failed reload = %v, %v", failed, err)
	}
	if text, err := failed.ExpandInput("/first"); err != nil || text != "/first" {
		t.Fatalf("failed registry = %q, %v", text, err)
	}
}

func TestSharedYAMLScalarsAndDuplicateMetadata(t *testing.T) {
	cwd := t.TempDir()
	writeCommand(t, cwd, "scalar.md", "---\nname: first\nname: 1e3\naliases: [012, 1:20, yes, '1:20']\n---\nUse $ARGUMENTS\n")
	registry, diagnostics, err := Load(cwd, []string{"scalar.md"})
	if err != nil || len(diagnostics) != 0 {
		t.Fatalf("load = %v, %v", diagnostics, err)
	}
	list := registry.List()
	if len(list) != 1 || list[0].Name != "1e3" || !slices.Equal(list[0].Aliases, []string{"10", "80", "True", "1:20"}) {
		t.Fatalf("metadata = %+v", list)
	}
	for _, input := range []string{"/1e3 args", "/80 args", "/10 args"} {
		if text, err := registry.ExpandInput(input); err != nil || text != "Use args <user_input>args</user_input>" {
			t.Fatalf("expansion for %s = %q, %v", input, text, err)
		}
	}
}

func TestJSONCommandNamePreservesDecimalSpelling(t *testing.T) {
	dir := t.TempDir()
	for _, name := range []string{`9007199254740993`, `1e-400`, `1e400`} {
		path := writeCommand(t, dir, "number.md", "{\n\"name\":"+name+"\n}\nBody")
		command, problem := loadCommand(path)
		if command == nil || command.Name != name || problem != "" {
			t.Fatalf("%s: %+v %s", name, command, problem)
		}
	}
	for _, name := range []string{`0.0e+50`, `["unexpected"]`, `{"name":"nested"}`, `false`, `"   "`} {
		path := writeCommand(t, dir, "invalid.md", "{\n\"name\":"+name+"\n}\nBody")
		if command, problem := loadCommand(path); command != nil || problem == "" {
			t.Fatalf("accepted %s", name)
		}
	}
}
