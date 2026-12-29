package metrics

import "testing"

func TestStatmRSSBytes(t *testing.T) {
	for _, page := range []uint64{4096, 16384, 65536} {
		if got, ok := statmRSSBytes("100\t17 4 1 0 3 0\n", page); !ok || got != 17*page {
			t.Errorf("page size %d: RSS = %d, ok = %t", page, got, ok)
		}
	}
	for _, bad := range []string{"", "100", "100 -1", "100 x", "100 3.5", "100 18446744073709551616", "100 4503599627370496"} {
		if _, ok := statmRSSBytes(bad, 4096); ok {
			t.Errorf("accepted invalid statm %q", bad)
		}
	}
	if _, ok := statmRSSBytes("100 17", 0); ok {
		t.Error("accepted a zero page size")
	}
}
