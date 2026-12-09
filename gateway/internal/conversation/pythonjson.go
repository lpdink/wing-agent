package conversation

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"math/big"
	"strconv"
	"strings"
)

// spacedJSON renders the ordered JSON used inside reminder text and message
// repr. Python's json.dumps uses spaces and retains Unicode and numeric type.
func spacedJSON(raw json.RawMessage) (string, error) {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	var text strings.Builder
	if err := appendJSONValue(&text, decoder); err != nil {
		return "", err
	}
	if _, err := decoder.Token(); err != io.EOF {
		return "", fmt.Errorf("expected one JSON value")
	}
	return text.String(), nil
}

func appendJSONValue(text *strings.Builder, decoder *json.Decoder) error {
	token, err := decoder.Token()
	if err != nil {
		return err
	}
	switch value := token.(type) {
	case json.Delim:
		if value == '{' {
			return appendJSONObject(text, decoder)
		}
		if value != '[' {
			return fmt.Errorf("unexpected JSON delimiter %q", value)
		}
		text.WriteRune(rune(value))
		for first := true; decoder.More(); first = false {
			if !first {
				text.WriteString(", ")
			}
			if err := appendJSONValue(text, decoder); err != nil {
				return err
			}
		}
		end, err := decoder.Token()
		if err != nil {
			return err
		}
		text.WriteRune(rune(end.(json.Delim)))
	case string:
		text.WriteString(jsonText(value))
	case json.Number:
		text.WriteString(pythonNumber(string(value)))
	case bool:
		text.WriteString(strconv.FormatBool(value))
	case nil:
		text.WriteString("null")
	}
	return nil
}

func appendJSONObject(text *strings.Builder, decoder *json.Decoder) error {
	type field struct {
		key, value string
	}
	var fields []field
	positions := make(map[string]int)
	for decoder.More() {
		token, err := decoder.Token()
		if err != nil {
			return err
		}
		key := token.(string)
		var value strings.Builder
		if err := appendJSONValue(&value, decoder); err != nil {
			return err
		}
		if index, found := positions[key]; found {
			fields[index].value = value.String()
		} else {
			positions[key] = len(fields)
			fields = append(fields, field{key, value.String()})
		}
	}
	if _, err := decoder.Token(); err != nil {
		return err
	}
	text.WriteByte('{')
	for i, field := range fields {
		if i > 0 {
			text.WriteString(", ")
		}
		text.WriteString(jsonText(field.key))
		text.WriteString(": ")
		text.WriteString(field.value)
	}
	text.WriteByte('}')
	return nil
}

// jsonText matches json.dumps(text, ensure_ascii=False) for valid UTF-8.
func jsonText(value string) string {
	var out strings.Builder
	out.WriteByte('"')
	const hex = "0123456789abcdef"
	for _, char := range value {
		switch char {
		case '"', '\\':
			out.WriteByte('\\')
			out.WriteRune(char)
		case '\b':
			out.WriteString(`\b`)
		case '\f':
			out.WriteString(`\f`)
		case '\n':
			out.WriteString(`\n`)
		case '\r':
			out.WriteString(`\r`)
		case '\t':
			out.WriteString(`\t`)
		default:
			if char < ' ' {
				out.WriteString(`\u00`)
				out.WriteByte(hex[char>>4])
				out.WriteByte(hex[char&15])
			} else {
				out.WriteRune(char)
			}
		}
	}
	out.WriteByte('"')
	return out.String()
}

func pythonNumber(number string) string {
	if !strings.ContainsAny(number, ".eE") {
		if number == "-0" {
			return "0"
		}
		return number
	}
	value, _ := strconv.ParseFloat(number, 64)
	if math.IsInf(value, 1) {
		return "Infinity"
	}
	if math.IsInf(value, -1) {
		return "-Infinity"
	}
	absolute := math.Abs(value)
	if absolute != 0 && (absolute < 1e-4 || absolute >= 1e16) {
		return strconv.FormatFloat(value, 'e', -1, 64)
	}
	fixed := strconv.FormatFloat(value, 'f', -1, 64)
	if !strings.Contains(fixed, ".") {
		fixed += ".0"
	}
	return fixed
}

// jsonInteger accepts the integer forms coerced from JSON by Pydantic.
func jsonInteger(raw json.RawMessage) (int64, bool) {
	if bytes.Equal(raw, []byte("true")) {
		return 1, true
	}
	if bytes.Equal(raw, []byte("false")) {
		return 0, true
	}
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		var value string
		if json.Unmarshal(raw, &value) != nil {
			return 0, false
		}
		text = trimSpace(value)
	}
	if integer, err := strconv.ParseInt(text, 10, 64); err == nil {
		return integer, true
	}
	if len(text) == 0 || len(text) > 128 || !strings.ContainsAny(text, ".eE") {
		return 0, false
	}
	if exponent := strings.IndexAny(text, "eE"); exponent != -1 {
		power, err := strconv.Atoi(text[exponent+1:])
		if err != nil || power < -128 || power > 128 {
			return 0, false
		}
	}
	if value, ok := new(big.Rat).SetString(text); ok && value.IsInt() && value.Num().IsInt64() {
		return value.Num().Int64(), true
	}
	return 0, false
}

// exactJSONInteger also accepts decimal JSON integers beyond int64. The
// bounded decoder handles the same legacy coercions for small values.
func exactJSONInteger(raw json.RawMessage) (json.Number, bool) {
	raw = bytes.TrimSpace(raw)
	if count, ok := jsonInteger(raw); ok {
		return exactTokenCount(count, ""), true
	}
	_, overflow := tokenCount(json.Number(raw))
	return overflow, overflow != ""
}

func jsonBool(raw json.RawMessage) (bool, bool) {
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		if json.Unmarshal(raw, &text) != nil {
			return false, false
		}
	}
	switch strings.ToLower(text) {
	case "true", "1", "t", "yes", "y", "on":
		return true, true
	case "false", "0", "f", "no", "n", "off":
		return false, true
	}
	return false, false
}

func jsonFloat(raw json.RawMessage) (float64, bool) {
	if bytes.Equal(raw, []byte("true")) {
		return 1, true
	}
	if bytes.Equal(raw, []byte("false")) {
		return 0, true
	}
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		if json.Unmarshal(raw, &text) != nil {
			return 0, false
		}
		text = trimSpace(text)
	}
	value, err := strconv.ParseFloat(text, 64)
	return value, err == nil && finite(value)
}

func finite(value float64) bool {
	return !math.IsInf(value, 0) && !math.IsNaN(value)
}
