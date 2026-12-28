package workspace

import (
	"fmt"
	"math"
	"os"
	"path/filepath"
	"testing"
)

func TestListSelectsSortedWindowAcrossReadBatches(t *testing.T) {
	dir := t.TempDir()
	for i := 259; i >= 0; i-- {
		path := filepath.Join(dir, fmt.Sprintf("F%03d", i))
		if err := os.WriteFile(path, nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Mkdir(filepath.Join(dir, "last directory"), 0o700); err != nil {
		t.Fatal(err)
	}
	result, err := List(t.Context(), dir, 130, 3)
	if err != nil || result.Total != 261 || result.NextOffset == nil || *result.NextOffset != 133 || len(result.Entries) != 3 {
		t.Fatalf("listing = %+v, %v", result, err)
	}
	for i, entry := range result.Entries {
		if entry.Name != fmt.Sprintf("F%03d", i+129) || entry.Type != "file" {
			t.Fatalf("entry %d = %+v", i, entry)
		}
	}
	empty, err := List(t.Context(), dir, math.MaxInt, 3)
	if err != nil || empty.Total != 261 || empty.NextOffset != nil || len(empty.Entries) != 0 {
		t.Fatalf("listing past end = %+v, %v", empty, err)
	}
}
