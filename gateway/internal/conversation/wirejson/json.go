// Package wirejson formats model inputs shared by history, prompts and providers.
package wirejson

import (
	"bytes"
	"encoding/json"
	"encoding/json/jsontext"
	"errors"
	"fmt"
	"strconv"
	"strings"
)

// Object validates a single object and keeps its original bytes when possible.
// A repeated member replaces the entire previous value at its first position.
func Object(raw []byte) (json.RawMessage, error) {
	v := jsontext.Value(raw)
	if v.Kind() != jsontext.KindBeginObject {
		return nil, errors.New("expected a JSON object")
	}
	if v.IsValid() {
		return raw, nil
	}
	if !v.IsValid(jsontext.AllowDuplicateNames(true)) {
		return nil, errors.New("invalid JSON or Unicode in object")
	}
	dec := jsontext.NewDecoder(bytes.NewReader(raw), jsontext.AllowDuplicateNames(true))
	return uniqueValue(dec), nil
}

// Only called for fully validated input containing duplicate names. Keep the
// numeric tokens intact even when the exponent does not fit a machine integer.
func uniqueValue(dec *jsontext.Decoder) []byte {
	switch dec.PeekKind() {
	case '{':
		_, _ = dec.ReadToken()
		var names []string
		values := make(map[string][]byte)
		for dec.PeekKind() != '}' {
			token, _ := dec.ReadToken()
			name := token.String()
			if _, seen := values[name]; !seen {
				names = append(names, name)
			}
			values[name] = uniqueValue(dec)
		}
		_, _ = dec.ReadToken()
		out := []byte{'{'}
		for i, name := range names {
			if i != 0 {
				out = append(out, ',')
			}
			out, _ = jsontext.AppendQuote(out, name)
			out = append(out, ':')
			out = append(out, values[name]...)
		}
		return append(out, '}')
	case '[':
		_, _ = dec.ReadToken()
		out := []byte{'['}
		for dec.PeekKind() != ']' {
			if len(out) > 1 {
				out = append(out, ',')
			}
			out = append(out, uniqueValue(dec)...)
		}
		_, _ = dec.ReadToken()
		return append(out, ']')
	default:
		value, _ := dec.ReadValue()
		return value.Clone()
	}
}

// Prompt is the text embedded in tool reminders and OpenAI arguments. Its
// whitespace, Unicode and number spelling are also measured for compaction.
func Prompt(raw []byte) (string, error) {
	obj, err := Object(raw)
	if err != nil {
		return "", err
	}
	dec := jsontext.NewDecoder(bytes.NewReader(obj))
	var out strings.Builder
	enc := jsontext.NewEncoder(&out, jsontext.SpaceAfterComma(true), jsontext.SpaceAfterColon(true))
	for {
		token, err := dec.ReadToken()
		if err != nil {
			return "", err
		}
		if token.Kind() == jsontext.KindNumber {
			err = enc.WriteValue(jsontext.Value(promptNumber(token.String())))
		} else {
			err = enc.WriteToken(token)
		}
		if err != nil {
			return "", err
		}
		if dec.StackDepth() == 0 {
			return strings.TrimSuffix(out.String(), "\n"), nil
		}
	}
}

// Nonzero checks a validated decimal token without evaluating its exponent.
func Nonzero(number string) bool {
	if index := strings.IndexAny(number, "eE"); index >= 0 {
		number = number[:index]
	}
	return strings.ContainsAny(number, "123456789")
}

// Preserve the established fixed/scientific notation for ordinary decimals.
// Keep long mantissas and extreme exponents verbatim. Never round through a float.
func promptNumber(raw string) string {
	if !strings.ContainsAny(raw, ".eE") {
		return raw
	}
	sign := ""
	mantissa := raw
	if raw[0] == '-' {
		sign, mantissa = "-", raw[1:]
	}
	power := 0
	if i := strings.IndexAny(mantissa, "eE"); i >= 0 {
		exponent, err := strconv.ParseInt(mantissa[i+1:], 10, 32)
		if err != nil {
			return raw
		}
		mantissa, power = mantissa[:i], int(exponent)
	}
	whole, fraction, _ := strings.Cut(mantissa, ".")
	digits := strings.TrimLeft(whole+fraction, "0")
	if digits == "" {
		return sign + "0.0"
	}
	point := len(digits) - len(fraction) + power
	digits = strings.TrimRight(digits, "0")
	if len(digits) > 15 || point < -323 || point > 309 {
		return raw
	}
	switch {
	case point <= -4 || point > 16:
		if len(digits) > 1 {
			digits = digits[:1] + "." + digits[1:]
		}
		return fmt.Sprintf("%s%se%+03d", sign, digits, point-1)
	case point <= 0:
		return sign + "0." + strings.Repeat("0", -point) + digits
	case point >= len(digits):
		return sign + digits + strings.Repeat("0", point-len(digits)) + ".0"
	default:
		return sign + digits[:point] + "." + digits[point:]
	}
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
