// Package wirejson formats JSON for upstream requests and cache observations.
package wirejson

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

// Canonical mirrors the Python cache serializer's sorted keys and numbers.
func Canonical(raw []byte) (string, error) { return formatJSON(raw, true) }

// ToolArguments keeps insertion order and uses Python spacing and numeric
// spelling where it can do so without changing the argument's number value.
func ToolArguments(raw []byte) (string, error) { return formatJSON(raw, false) }

func formatJSON(raw []byte, canonical bool) (string, error) {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	var out strings.Builder
	if err := writeJSONValue(&out, decoder, canonical); err != nil {
		return "", err
	}
	if _, err := decoder.Token(); err != io.EOF {
		return "", fmt.Errorf("unexpected data after JSON value")
	}
	return out.String(), nil
}

func writeJSONValue(out *strings.Builder, decoder *json.Decoder, canonical bool) error {
	token, err := decoder.Token()
	if err != nil {
		return err
	}
	switch value := token.(type) {
	case json.Delim:
		switch value {
		case '{':
			return writeJSONObject(out, decoder, canonical)
		case '[':
			out.WriteByte('[')
			for i := 0; decoder.More(); i++ {
				if i > 0 {
					writeSeparator(out, ',', canonical)
				}
				if err := writeJSONValue(out, decoder, canonical); err != nil {
					return err
				}
			}
			out.WriteByte(']')
			_, err = decoder.Token()
			return err
		}
		return fmt.Errorf("unexpected JSON delimiter %q", value)
	case string:
		AppendString(out, value)
	case json.Number:
		raw := value.String()
		formatted := pythonNumber(raw)
		if !canonical && formatted != raw && !sameDecimalValue(raw, formatted) {
			formatted = raw
		}
		out.WriteString(formatted)
	case bool:
		out.WriteString(strconv.FormatBool(value))
	case nil:
		out.WriteString("null")
	}
	return nil
}

func writeJSONObject(out *strings.Builder, decoder *json.Decoder, canonical bool) error {
	var keys []string
	values := make(map[string]string)
	for decoder.More() {
		token, err := decoder.Token()
		if err != nil {
			return err
		}
		key, ok := token.(string)
		if !ok {
			return fmt.Errorf("invalid JSON member name")
		}
		var value strings.Builder
		if err := writeJSONValue(&value, decoder, canonical); err != nil {
			return err
		}
		if _, exists := values[key]; !exists {
			keys = append(keys, key)
		}
		values[key] = value.String()
	}
	if _, err := decoder.Token(); err != nil {
		return err
	}
	if canonical {
		slices.Sort(keys)
	}
	out.WriteByte('{')
	for i, key := range keys {
		if i > 0 {
			writeSeparator(out, ',', canonical)
		}
		AppendString(out, key)
		writeSeparator(out, ':', canonical)
		out.WriteString(values[key])
	}
	out.WriteByte('}')
	return nil
}

func writeSeparator(out *strings.Builder, delimiter byte, canonical bool) {
	out.WriteByte(delimiter)
	if !canonical {
		out.WriteByte(' ')
	}
}

func AppendString(out *strings.Builder, text string) {
	out.WriteByte('"')
	start := 0
	for i, r := range text {
		var escape string
		switch r {
		case '"':
			escape = `\"`
		case '\\':
			escape = `\\`
		case '\b':
			escape = `\b`
		case '\f':
			escape = `\f`
		case '\n':
			escape = `\n`
		case '\r':
			escape = `\r`
		case '\t':
			escape = `\t`
		default:
			if r < 0x20 {
				escape = fmt.Sprintf(`\u%04x`, r)
			}
			if r == utf8.RuneError && text[i] >= 0x80 {
				if _, width := utf8.DecodeRuneInString(text[i:]); width == 1 {
					escape = "\ufffd"
				}
			}
		}
		if escape != "" {
			out.WriteString(text[start:i])
			out.WriteString(escape)
			start = i + 1
		}
	}
	out.WriteString(text[start:])
	out.WriteByte('"')
}

func pythonNumber(text string) string {
	if !strings.ContainsAny(text, ".eE") {
		if text == "-0" {
			return "0"
		}
		return text
	}
	value, err := strconv.ParseFloat(text, 64)
	if err != nil {
		// Keep the original JSON number if it exceeds the floating-point range.
		return text
	}
	abs := value
	if abs < 0 {
		abs = -abs
	}
	if abs != 0 && abs < 1e-4 || abs >= 1e16 {
		return strconv.FormatFloat(value, 'e', -1, 64)
	}
	formatted := strconv.FormatFloat(value, 'f', -1, 64)
	if !strings.Contains(formatted, ".") {
		formatted += ".0"
	}
	return formatted
}

// Compare the exact decimals before using a float-derived spelling on wire.
func sameDecimalValue(a, b string) bool {
	left, leftExponent, ok := decimalParts(a)
	right, rightExponent, rightOK := decimalParts(b)
	return ok && rightOK && left == right && leftExponent == rightExponent
}

func decimalParts(number string) (digits string, exponent int64, ok bool) {
	mantissa, exp, hasExponent := strings.Cut(strings.ToLower(number), "e")
	if hasExponent {
		var err error
		exponent, err = strconv.ParseInt(exp, 10, 32)
		if err != nil {
			return "", 0, false
		}
	}
	negative := strings.HasPrefix(mantissa, "-")
	integer, fraction, _ := strings.Cut(strings.TrimPrefix(mantissa, "-"), ".")
	combined := strings.TrimLeft(integer+fraction, "0")
	if combined == "" {
		return "0", 0, true
	}
	digits = strings.TrimRight(combined, "0")
	if negative {
		digits = "-" + digits
		combined = "-" + combined
	}
	return digits, exponent + int64(len(combined)-len(digits)-len(fraction)), true
}

func Marshal(value any) ([]byte, error) {
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return nil, err
	}
	return buffer.Bytes()[:buffer.Len()-1], nil
}
