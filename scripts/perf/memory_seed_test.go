// Loaded into internal/memory with go test -overlay for fixture preparation only.
package memory

import (
	"context"
	"database/sql"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"testing"
)

func TestPerfSeed(t *testing.T) {
	dir := os.Getenv("PERF_SEED_DIR")
	input, err := os.Open(filepath.Join(dir, "rows.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	defer input.Close()
	store := New(filepath.Join(dir, "memory.db"), nil)
	defer func() {
		if err := store.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	decoder := json.NewDecoder(input)
	root := os.Getenv("PERF_HISTORY_ROOT")
	var count int64
	var done bool
	for !done {
		err := store.transact(t.Context(), "seed", true, func(ctx context.Context, tx *sql.Tx) error {
			for range 256 {
				var d document
				if err := decoder.Decode(&d.Detail); err != nil {
					if err == io.EOF {
						done = true
						return nil
					}
					t.Fatal(err)
				}
				if d.Source == Trace {
					d.root = &root
				}
				inserted, err := insertDocument(ctx, tx, d)
				if err != nil {
					t.Fatal(err)
				}
				count++
				if inserted.ID != count {
					t.Fatalf("row %d has id %d", count, inserted.ID)
				}
			}
			return nil
		})
		if err != nil {
			t.Fatal(err)
		}
	}
}
