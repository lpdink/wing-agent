package session

import (
	"fmt"
	"os"
	"path/filepath"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func BenchmarkListDelta(b *testing.B) {
	root := b.TempDir()
	for i := range 2048 {
		if err := os.Mkdir(filepath.Join(root, fmt.Sprintf("s%04d", i)), 0o700); err != nil {
			b.Fatal(err)
		}
	}
	// Pick hits near the end of the filesystem's enumeration, independent of lexical order.
	dir, err := os.Open(root)
	if err != nil {
		b.Fatal(err)
	}
	names, err := dir.Readdirnames(-1)
	dir.Close()
	if err != nil {
		b.Fatal(err)
	}
	store, err := storage.NewFile(root)
	if err != nil {
		b.Fatal(err)
	}
	hits := names[len(names)-8:]
	missing := make([]string, len(hits))
	for i, id := range hits {
		if err := store.SaveMetadata(id, storage.Metadata{SessionName: &id}); err != nil {
			b.Fatal(err)
		}
		missing[i] = "x" + id[1:]
	}
	cfg := serviceConfig(b)
	service := NewService(b.Context(), Options{File: store, Config: func() *settings.Config { return cfg }})
	defer service.Close(b.Context())
	for _, n := range []int{1, 8} {
		for _, tc := range []struct {
			name string
			ids  []string
		}{{"hit", hits[:n]}, {"missing", missing[:n]}} {
			b.Run(fmt.Sprintf("%s/%d", tc.name, n), func(b *testing.B) {
				ctx := b.Context()
				for b.Loop() {
					rows, err := service.ReadListRows(ctx, tc.ids)
					if err != nil {
						b.Fatal(err)
					}
					for i, id := range tc.ids {
						if (rows[i] != nil) != (tc.name == "hit") || rows[i] != nil && rows[i].ID != id {
							b.Fatalf("unexpected row for %q: %+v", id, rows[i])
						}
					}
				}
			})
		}
	}
}
