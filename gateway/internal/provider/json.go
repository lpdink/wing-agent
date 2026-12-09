package provider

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

// Python serializes tool arguments with insertion order and spaces, and cache
// segments with sorted keys and no spaces. Preserve numbers through both paths.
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
		writeJSONString(out, value)
	case json.Number:
		out.WriteString(pythonNumber(value.String()))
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
		writeJSONString(out, key)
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

func writeJSONString(out *strings.Builder, text string) {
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

func marshalJSON(value any) ([]byte, error) {
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return nil, err
	}
	return buffer.Bytes()[:buffer.Len()-1], nil
}
