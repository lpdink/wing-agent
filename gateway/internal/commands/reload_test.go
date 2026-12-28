package commands

import (
	"os"
	"slices"
	"testing"
)

func TestBrokenOverrideKeepsEarlierCommandUntilReload(t *testing.T) {
	dir := t.TempDir()
	writeCommand(t, dir, "base.md", "---\nname: review\naliases: [old]\n---\nBase")
	override := writeCommand(t, dir, "team/review.md", "{\n\"name\": \"review\",\n}\nBroken")
	patterns := []string{"*", "team/*.md"}
	first, warnings, err := Load(dir, patterns)
	if err != nil || len(warnings) != 1 || warnings[0].Path != override || warnings[0].Message == "" {
		t.Fatalf("initial scan = %v, %v", warnings, err)
	}
	if text, err := first.ExpandInput("/old"); err != nil || text != "Base" {
		t.Fatalf("fallback = %q, %v", text, err)
	}
	writeCommand(t, dir, "team/review.md", "{\n\"name\": \"review\", \"aliases\": [\"rv\"]\n}\nTeam")
	second, warnings, err := Load(dir, patterns)
	if err != nil || len(warnings) != 0 {
		t.Fatalf("reload = %v, %v", warnings, err)
	}
	if got := second.List(); len(got) != 1 || got[0].Name != "review" || !slices.Equal(got[0].Aliases, []string{"rv"}) {
		t.Fatalf("registered = %+v", got)
	}
	if text, err := second.ExpandInput("/old"); err != nil || text != "/old" {
		t.Fatalf("stale alias = %q, %v", text, err)
	}
	if err := os.WriteFile(override, []byte{0xff}, 0o600); err != nil {
		t.Fatal(err)
	}
	if text, err := second.ExpandInput("/rv check"); err == nil || text != "/rv check" {
		t.Fatalf("unreadable override = %q, %v", text, err)
	}
	if text, err := first.ExpandInput("/review"); err != nil || text != "Base" {
		t.Fatalf("old snapshot = %q, %v", text, err)
	}
}

func TestIncompleteCommandCannotClaimAlias(t *testing.T) {
	dir := t.TempDir()
	writeCommand(t, dir, "base.md", "---\nname: review\n---\nReviewed")
	writeCommand(t, dir, "template.md", "Draft without metadata")
	writeCommand(t, dir, "disabled.md", "---\nname: off\naliases: [draft]\n---\nDisabled")
	registry, warnings, err := Load(dir, []string{"*.md"})
	if err != nil || len(warnings) != 2 || len(registry.List()) != 1 {
		t.Fatalf("scan = %+v, %v", warnings, err)
	}
	if text, err := registry.ExpandInput("/draft inspect"); err != nil || text != "/draft inspect" {
		t.Fatalf("disabled alias = %q, %v", text, err)
	}
	writeCommand(t, dir, "disabled.md", "---\nname: 'off'\naliases: [draft]\n---\nLiteral name")
	registry, warnings, err = Load(dir, []string{"*.md"})
	if err != nil || len(warnings) != 1 {
		t.Fatalf("reload = %+v, %v", warnings, err)
	}
	if text, err := registry.ExpandInput("/draft"); err != nil || text != "Literal name" {
		t.Fatalf("repaired alias = %q, %v", text, err)
	}
}
