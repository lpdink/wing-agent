package webfetch

import (
	"bytes"
	"compress/zlib"
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
)

// Under -race the first PDFium compilation alone can exceed the extraction
// deadline. Prime only the compiled code and keep each document in its own pool.
func warmPDFCompiler(t *testing.T) {
	t.Helper()
	pool, err := newPDFPool(t.Context(), pdfRuntime)
	if err != nil {
		t.Fatalf("compile embedded PDFium: %v", err)
	}
	if err := pool.Close(); err != nil {
		t.Fatalf("close PDFium warmup pool: %v", err)
	}
}

// Build a PDF with compressed page streams and a real cross-reference table.
func pdfFixture(encrypted bool, pages ...string) []byte {
	var b bytes.Buffer
	b.WriteString("%PDF-1.5\n")
	var offsets []int
	object := func(body string) {
		offsets = append(offsets, b.Len())
		fmt.Fprintf(&b, "%d 0 obj\n%s\nendobj\n", len(offsets), body)
	}
	object("<< /Type /Catalog /Pages 2 0 R >>")
	var kids strings.Builder
	for i := range pages {
		fmt.Fprintf(&kids, "%d 0 R ", 4+2*i)
	}
	object(fmt.Sprintf("<< /Type /Pages /Kids [%s] /Count %d /MediaBox [0 0 612 792] /Resources << /Font << /F 3 0 R >> >> >>", kids.String(), len(pages)))
	object("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>")
	var buf bytes.Buffer
	w := zlib.NewWriter(&buf)
	for i, page := range pages {
		object(fmt.Sprintf("<< /Type /Page /Parent 2 0 R /Contents %d 0 R >>", 5+2*i))
		buf.Reset()
		w.Reset(&buf)
		w.Write([]byte(page))
		w.Close()
		object(fmt.Sprintf("<< /Length %d /Filter /FlateDecode >>\nstream\n%s\nendstream", buf.Len(), buf.Bytes()))
	}
	trailer := ""
	if encrypted {
		object("<< /Filter /Standard /V 1 /R 2 /P -4 /U (01234567890123456789012345678901) /O (01234567890123456789012345678901) >>")
		trailer = fmt.Sprintf("/Encrypt %d 0 R /ID [<00112233><00112233>]", len(offsets))
	}
	xref := b.Len()
	fmt.Fprintf(&b, "xref\n0 %d\n0000000000 65535 f \n", len(offsets)+1)
	for _, offset := range offsets {
		fmt.Fprintf(&b, "%010d 00000 n \n", offset)
	}
	fmt.Fprintf(&b, "trailer\n<< /Size %d /Root 1 0 R %s >>\nstartxref\n%d\n%%%%EOF\n", len(offsets)+1, trailer, xref)
	return b.Bytes()
}

func TestPDFMarkdown(t *testing.T) {
	warmPDFCompiler(t)
	data := pdfFixture(false, `BT /F 12 Tf 48 740 Td (Abstract) Tj
0 -28 Td (The first sentence continues across this line) Tj
0 -14 Td (and ends here.) Tj
0 -22 Td (A new paragraph.) Tj ET`, "", `BT /F 10 Tf 48 650 Td (Caf\351) Tj 0 -12 Td (Results) Tj ET`)
	got, err := pdfMarkdown(t.Context(), data)
	if err != nil {
		t.Fatal(err)
	}
	want := "## Page 1\n\nAbstract\n\nThe first sentence continues across this line and ends here.\n\nA new paragraph.\n\n## Page 2\n\n## Page 3\n\nCafé  \nResults"
	if got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestPDFRejects(t *testing.T) {
	warmPDFCompiler(t)
	dense := strings.Repeat("("+strings.Repeat("a", 30000)+") Tj 0 -12 Td ", 5)
	for _, tt := range []struct {
		name string
		data []byte
		want string
	}{
		{"invalid", []byte("%PDF-1.5\ninvalid"), "open PDF"},
		{"encrypted", pdfFixture(true, ""), "encrypted PDF"},
		{"no text", pdfFixture(false, "0 0 612 792 re f"), "OCR"},
		{"size", make([]byte, maxBody+1), "input limit"},
		{"pages", pdfFixture(false, make([]string, pdfMaxPages+1)...), "pages"},
		{"page text", pdfFixture(false, "BT /F 10 Tf 40 700 Td "+dense+" ET"), "too much text"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			got, err := pdfMarkdown(t.Context(), tt.data)
			if got != "" || err == nil || !strings.Contains(err.Error(), tt.want) {
				t.Fatalf("got %q, %v", got, err)
			}
		})
	}
}

func TestPDFCanceled(t *testing.T) {
	pdfSlot <- struct{}{}
	defer func() { <-pdfSlot }()
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if got, err := pdfMarkdown(ctx, nil); got != "" || !errors.Is(err, context.Canceled) {
		t.Fatalf("got %q, %v", got, err)
	}
}

func TestPDFMemoryLimit(t *testing.T) {
	warmPDFCompiler(t)
	// A ceiling below the embedded module's minimum must fail closed.
	if got, err := extractPDF(t.Context(), nil, pdfRuntime.WithMemoryLimitPages(1)); got != "" || err == nil || !strings.Contains(err.Error(), "initialize PDF parser") {
		t.Fatalf("startup: %q, %v", got, err)
	}
	// Lower the sandbox ceiling to exercise decompression failure with a small fixture.
	data := pdfFixture(false, strings.Repeat(" ", 16<<20)+"BT /F 10 Tf (large) Tj ET")
	got, err := extractPDF(t.Context(), data, pdfRuntime.WithMemoryLimitPages(20*pdfPagesPerMiB))
	if got != "" || !errors.Is(err, errPDFRead) {
		t.Fatalf("got %q, %v", got, err)
	}
	got, err = pdfMarkdown(t.Context(), pdfFixture(false, "BT /F 10 Tf 40 700 Td (healthy) Tj ET"))
	if err != nil || !strings.Contains(got, "healthy") {
		t.Fatalf("after memory limit: %q, %v", got, err)
	}
}

func TestPDFWords(t *testing.T) {
	got := pdfJoinWords("source or target. source\ufffetarget transduc\ufffetion English\ufffeto-German New\ufffeYork")
	if got != "source or target. source-target transduction English-to-German New-York" {
		t.Fatal(got)
	}
}

func TestPDFLineBreaks(t *testing.T) {
	for _, tt := range []struct{ a, b, want string }{
		{"第一行中文", "换行继续", ""},
		{"Model A WSJ only, discriminative 91.3", "Model B", "  \n"},
		{"A continuation after a split transduc\ufffetion", "model", " "},
	} {
		gap := 12.0
		if strings.ContainsRune(tt.a, '\ufffe') {
			gap *= 2
		}
		got := pdfLineBreak(pdfLine{tt.a, 100, 10}, pdfLine{tt.b, 100 - gap, 10})
		if got != tt.want {
			t.Errorf("after %q: %q", tt.a, got)
		}
	}
}
