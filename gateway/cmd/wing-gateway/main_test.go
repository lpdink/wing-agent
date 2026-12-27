package main

import (
	"runtime/debug"
	"testing"
)

func TestVCSCommitMatchesCLI(t *testing.T) {
	settings := []debug.BuildSetting{{Key: "vcs", Value: "git"}}
	if got := vcsCommit(settings); got != "" {
		t.Fatalf("missing revision reported as %q", got)
	}
	for revision, want := range map[string]string{"0123456789abcdef": "0123456", "abc": "abc"} {
		got := vcsCommit(append(settings, debug.BuildSetting{Key: "vcs.revision", Value: revision}))
		if got != want {
			t.Errorf("vcs.revision %q: got %q, want %q", revision, got, want)
		}
	}
}
