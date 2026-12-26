package memory

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

type InputError struct{ Field, Detail string }

func (e *InputError) Error() string {
	if e.Field == "" {
		return e.Detail
	}
	return e.Field + ": " + e.Detail
}

var integerInput = regexp.MustCompile(`^-?[0-9]+$`)

// DecodeInput enforces the Memory request and tool convention: omitted
// arguments are optional, while an explicitly supplied null is invalid.
func DecodeInput(raw []byte, into any, required ...string) error {
	if !utf8.Valid(raw) || !validSurrogates(raw) {
		return &InputError{Detail: "Invalid UTF-8 text"}
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil || fields == nil {
		return &InputError{Detail: "Input should be a valid object"}
	}
	for _, key := range required {
		if fields[key] == nil {
			return &InputError{key, "Field required"}
		}
	}
	keys := make(map[string]bool)
	for _, field := range reflect.VisibleFields(reflect.TypeOf(into).Elem()) {
		if name, _, _ := strings.Cut(field.Tag.Get("json"), ","); name != "" && name != "-" {
			keys[name] = true
		}
	}
	for key, value := range fields {
		if !keys[key] {
			return &InputError{key, "Extra inputs are not permitted"}
		}
		if bytes.Equal(value, []byte("null")) {
			return &InputError{key, "Omit unused fields"}
		}
		if key == "sources" && value[0] == '[' {
			var items []json.RawMessage
			if json.Unmarshal(value, &items) == nil && slices.ContainsFunc(items, func(v json.RawMessage) bool { return len(v) == 0 || v[0] != '"' }) {
				return &InputError{key, "Input should be a valid string"}
			}
		}
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(into); err != nil {
		var mismatch *json.UnmarshalTypeError
		if errors.As(err, &mismatch) {
			typ := mismatch.Type.Kind().String()
			if typ == "int64" {
				typ = "integer"
				if integerInput.Match(fields[mismatch.Field]) {
					switch mismatch.Field {
					case "id":
						return invalid("id must be a positive integer up to 9223372036854775807.")
					case "limit":
						return invalid("limit must be an integer from 1 to 100.")
					case "offset":
						return invalid("offset must be an integer from 0 to 9223372036854775807.")
					}
				}
			}
			return &InputError{mismatch.Field, "Input should be a valid " + typ}
		}

		return err
	}
	return nil
}

// Go's JSON decoder replaces isolated surrogates instead of returning an error.
func validSurrogates(raw []byte) bool {
	for i := 0; i+1 < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		i++
		if raw[i] != 'u' || i+5 > len(raw) {
			continue
		}
		code, _ := strconv.ParseUint(string(raw[i+1:i+5]), 16, 16)
		i += 4
		if code >= 0xdc00 && code <= 0xdfff {
			return false
		}
		if code < 0xd800 || code > 0xdbff {
			continue
		}
		if i+6 >= len(raw) || raw[i+1] != '\\' || raw[i+2] != 'u' {
			return false
		}
		next, _ := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
		if next < 0xdc00 || next > 0xdfff {
			return false
		}
		i += 6
	}
	return true
}

// decodeObject uses the decoder's tokens to reject duplicate Dream fields.
func decodeObject(raw json.RawMessage) (map[string]json.RawMessage, error) {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	start, err := decoder.Token()
	if err != nil || start != json.Delim('{') {
		return nil, fmt.Errorf("expected JSON object")
	}
	fields := make(map[string]json.RawMessage)
	for decoder.More() {
		key, err := decoder.Token()
		if err != nil {
			return nil, err
		}
		name, ok := key.(string)
		if !ok || fields[name] != nil {
			return nil, fmt.Errorf("duplicate or invalid candidate field")
		}
		var field json.RawMessage
		if err := decoder.Decode(&field); err != nil {
			return nil, err
		}
		fields[name] = field
	}
	if _, err := decoder.Token(); err != nil {
		return nil, err
	}
	if _, err := decoder.Token(); !errors.Is(err, io.EOF) {
		return nil, fmt.Errorf("unexpected extra JSON value")
	}
	return fields, nil
}
