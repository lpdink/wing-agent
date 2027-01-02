package webfetch

import (
	"context"
	"errors"
	"fmt"
	"io"
	"regexp"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/klippa-app/go-pdfium"
	pdferrors "github.com/klippa-app/go-pdfium/errors"
	"github.com/klippa-app/go-pdfium/references"
	"github.com/klippa-app/go-pdfium/requests"
	"github.com/klippa-app/go-pdfium/webassembly"
	"github.com/tetratelabs/wazero"
	"github.com/tetratelabs/wazero/api"
	"github.com/tetratelabs/wazero/experimental"
)

const (
	pdfPagesPerMiB  = (1 << 20) / (64 << 10)
	pdfMaxPages     = 500
	pdfMaxPageChars = 128 << 10
	pdfMaxOutput    = 4 << 20
)

var (
	pdfSlot    = make(chan struct{}, 1)
	pdfRuntime = wazero.NewRuntimeConfig().
			WithCoreFeatures(api.CoreFeaturesV2 | experimental.CoreFeaturesExceptionHandling).
			WithCompilationCache(wazero.NewCompilationCache()).
			WithMemoryLimitPages(128 * pdfPagesPerMiB). // 128 MiB including decompressed streams.
			WithCloseOnContextDone(true)
	errPDFRead      = errors.New("invalid PDF content or resource limit exceeded. Try a smaller text PDF")
	errPDFEncrypted = errors.New("encrypted PDF: provide an unencrypted copy")
)

func pdfMarkdown(ctx context.Context, data []byte) (string, error) {
	return extractPDF(ctx, data, pdfRuntime)
}

func newPDFPool(ctx context.Context, cfg wazero.RuntimeConfig) (pdfium.Pool, error) {
	// Share compiled code only. go-pdfium's default FS mounts the host root.
	return webassembly.Init(webassembly.Config{
		Context: ctx, RuntimeConfig: cfg, MaxTotal: 1,
		FSConfig: wazero.NewFSConfig(), Stdout: io.Discard, Stderr: io.Discard,
	})
}

func extractPDF(ctx context.Context, data []byte, cfg wazero.RuntimeConfig) (md string, err error) {
	ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	defer func() {
		if recover() != nil {
			md, err = "", errors.New("PDF parser failed")
		}
		if ctx.Err() != nil {
			md, err = "", ctx.Err()
		}
	}()
	if len(data) > maxBody {
		return "", errors.New("PDF exceeds 16 MiB input limit")
	}
	select {
	case pdfSlot <- struct{}{}:
		defer func() { <-pdfSlot }()
	case <-ctx.Done():
		return "", ctx.Err()
	}
	if ctx.Err() != nil {
		return "", ctx.Err()
	}
	pool, err := newPDFPool(ctx, cfg)
	if err != nil {
		return "", fmt.Errorf("initialize PDF parser: %w", err)
	}
	defer pool.Close()
	p, err := pool.GetInstanceWithContext(ctx)
	if err != nil {
		return "", fmt.Errorf("start PDF parser: %w", err)
	}
	defer p.Close()
	return pdfDocument(p, data)
}

func pdfDocument(p pdfium.Pdfium, data []byte) (string, error) {
	doc, err := p.OpenDocument(&requests.OpenDocument{File: &data})
	if errors.Is(err, pdferrors.ErrPassword) || errors.Is(err, pdferrors.ErrSecurity) {
		return "", errPDFEncrypted
	}
	if err != nil {
		return "", errors.New("cannot open PDF. Check that the file is a valid PDF within the resource limits")
	}
	security, err := p.FPDF_GetSecurityHandlerRevision(&requests.FPDF_GetSecurityHandlerRevision{Document: doc.Document})
	if err != nil {
		return "", errPDFRead
	}
	if security.SecurityHandlerRevision != -1 {
		return "", errPDFEncrypted
	}
	pages, err := p.FPDF_GetPageCount(&requests.FPDF_GetPageCount{Document: doc.Document})
	if err != nil {
		return "", errPDFRead
	}
	if pages.PageCount > pdfMaxPages {
		return "", fmt.Errorf("PDF exceeds %d pages", pdfMaxPages)
	}
	var out strings.Builder
	hasText := false
	for i := 0; i < pages.PageCount; i++ {
		text, err := pdfPage(p, doc.Document, i)
		if err != nil {
			return "", fmt.Errorf("read PDF page %d: %w", i+1, err)
		}
		fmt.Fprintf(&out, "## Page %d\n\n", i+1)
		if text != "" {
			hasText = true
			out.WriteString(text)
			out.WriteString("\n\n")
		}
		if out.Len() > pdfMaxOutput {
			return "", errors.New("PDF text exceeds 4 MiB output limit")
		}
	}
	if !hasText {
		return "", errors.New("PDF has no extractable text. Scanned documents require OCR")
	}
	return pdfJoinWords(strings.TrimSpace(out.String())), nil
}

func pdfPage(p pdfium.Pdfium, doc references.FPDF_DOCUMENT, index int) (string, error) {
	page, err := p.FPDF_LoadPage(&requests.FPDF_LoadPage{Document: doc, Index: index})
	if err != nil {
		return "", errPDFRead
	}
	defer p.FPDF_ClosePage(&requests.FPDF_ClosePage{Page: page.Page})
	tp, err := p.FPDFText_LoadPage(&requests.FPDFText_LoadPage{Page: requests.Page{ByReference: &page.Page}})
	if err != nil {
		return "", errPDFRead
	}
	defer p.FPDFText_ClosePage(&requests.FPDFText_ClosePage{TextPage: tp.TextPage})
	n, err := p.FPDFText_CountChars(&requests.FPDFText_CountChars{TextPage: tp.TextPage})
	if err != nil {
		return "", errPDFRead
	}
	if n.Count == 0 {
		return "", nil
	}
	if n.Count < 0 || n.Count > pdfMaxPageChars {
		return "", fmt.Errorf("too much text on a single page (limit %d characters)", pdfMaxPageChars)
	}
	text, err := p.FPDFText_GetText(&requests.FPDFText_GetText{TextPage: tp.TextPage, Count: n.Count})
	if err != nil {
		return "", errPDFRead
	}
	return pdfParagraphs(p, tp.TextPage, text.Text)
}

type pdfLine struct {
	text    string
	y, size float64
}

func pdfParagraphs(p pdfium.Pdfium, page references.FPDF_TEXTPAGE, text string) (string, error) {
	var out strings.Builder
	var prev pdfLine
	offset := 0
	for raw := range strings.SplitAfterSeq(text, "\n") {
		start := offset
		offset += utf8.RuneCountInString(raw)
		line := strings.TrimSpace(raw)
		if line == "" {
			continue
		}
		// Generated spaces and unmapped glyphs can make text and character indices differ.
		idx, err := p.FPDFText_GetCharIndexFromTextIndex(&requests.FPDFText_GetCharIndexFromTextIndex{TextPage: page, NTextIndex: start})
		if err != nil {
			return "", errPDFRead
		}
		origin, err := p.FPDFText_GetCharOrigin(&requests.FPDFText_GetCharOrigin{TextPage: page, Index: idx.CharIndex})
		if err != nil {
			return "", errPDFRead
		}
		size, err := p.FPDFText_GetFontSize(&requests.FPDFText_GetFontSize{TextPage: page, Index: idx.CharIndex})
		if err != nil {
			return "", errPDFRead
		}
		cur := pdfLine{line, origin.Y, size.FontSize}
		if out.Len() != 0 {
			out.WriteString(pdfLineBreak(prev, cur))
		}
		out.WriteString(line)
		prev = cur
	}
	return out.String(), nil
}

func pdfLineBreak(prev, cur pdfLine) string {
	// PDFium joins hyphenated lines with U+FFFE, so one string may span multiple baselines.
	gap := prev.y - cur.y
	em := max(prev.size, cur.size, 6)
	wraps := strings.Count(prev.text, "\ufffe")
	if gap < -em/2 || gap > em*(1.55+1.1*float64(wraps)) {
		return "\n\n"
	}
	last, _ := utf8.DecodeLastRuneInString(prev.text)
	first, _ := utf8.DecodeRuneInString(cur.text)
	if strings.ContainsRune(".,!?，。！？、", first) || unicode.Is(unicode.Han, last) && unicode.Is(unicode.Han, first) {
		return ""
	}
	// Keep short labels and numeric rows separate without breaking wrapped prose.
	numeric := unicode.IsDigit(last) && strings.Contains(prev.text, ".") && !unicode.IsLower(first)
	if gap > em/2 && (utf8.RuneCountInString(prev.text) < 35 || numeric) {
		return "  \n"
	}
	return " "
}

var pdfSplitWord = regexp.MustCompile(`\pL+\x{fffe}\pL+(-\pL+)*`)

func pdfJoinWords(text string) string {
	if !strings.ContainsRune(text, '\ufffe') {
		return text
	}
	// A break can hide a real compound hyphen. Prefer spellings seen elsewhere in this document.
	words := make(map[string]bool)
	for word := range strings.FieldsFuncSeq(text, func(r rune) bool { return !unicode.IsLetter(r) && r != '\ufffe' }) {
		if len(words) >= 32768 {
			break
		}
		words[word] = true
	}
	text = pdfSplitWord.ReplaceAllStringFunc(text, func(word string) string {
		a, b, _ := strings.Cut(word, "\ufffe")
		first, _ := utf8.DecodeRuneInString(b)
		compound := words[a] && (words[b] || len(a) > 5) && !words[a+b]
		if unicode.IsUpper(first) || strings.Contains(b, "-") || compound {
			return a + "-" + b
		}
		return a + b
	})
	return strings.ReplaceAll(text, "\ufffe", "-")
}
