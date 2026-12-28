package httpapi

import (
	"encoding/json"
	"errors"
	"strconv"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/scalar"
)

const (
	invalidInteger      = "Input should be a valid integer"
	invalidIntegerText  = invalidInteger + ", unable to parse string as an integer"
	integerTooLarge     = "Unable to parse input string as an integer, exceeded maximum size"
	invalidFinite       = "Input should be a finite number"
	invalidFraction     = invalidInteger + ", got a number with a fractional part"
	invalidBooleanValue = invalidBoolean + ", unable to interpret input"
)

// scalarValidationError carries the public validation detail verbatim.
type scalarValidationError string

func (e scalarValidationError) Error() string { return string(e) }

// The text form has a public size error separate from field range validation.
func integerField(text string) (string, string) {
	digits, err := scalar.IntegerText(text)
	if err != nil {
		return "", invalidIntegerText
	}
	if len(strings.TrimPrefix(digits, "-")) > 4300 {
		return "", integerTooLarge
	}
	return digits, ""
}

// mediaInteger is used by both HTTP and WebSocket MediaRef inputs.
type mediaInteger int64

func (n *mediaInteger) UnmarshalJSON(raw []byte) error {
	text := string(raw)
	if strings.HasPrefix(text, `"`) {
		var value string
		if err := json.Unmarshal(raw, &value); err != nil {
			return scalarValidationError(invalidIntegerText)
		}
		digits, issue := integerField(value)
		if issue != "" {
			return scalarValidationError(issue)
		}
		text = digits
	} else if strings.ContainsAny(text, ".eE") {
		v, err := scalar.Int64(text)
		if err == scalar.ErrFraction {
			return scalarValidationError(invalidFraction)
		}
		if errors.Is(err, strconv.ErrRange) {
			// Only classify the public error here. Never convert a rounded value to an integer.
			if _, err := strconv.ParseFloat(text, 64); errors.Is(err, strconv.ErrRange) {
				return scalarValidationError(invalidFinite)
			}
			return scalarValidationError(integerTooLarge)
		}
		if err != nil {
			return scalarValidationError(invalidInteger)
		}
		*n = mediaInteger(v)
		return nil
	}
	value, err := strconv.ParseInt(text, 10, 64)
	if err != nil && !errors.Is(err, strconv.ErrRange) {
		return scalarValidationError(invalidInteger)
	}
	// Both saturated bounds fail media validation. Keep the session's field error order.
	*n = mediaInteger(value)
	return nil
}

func decodeModelBoolean(raw json.RawMessage) (bool, string) {
	value, err := scalar.Bool(raw)
	if err == scalar.ErrBooleanValue {
		return false, invalidBooleanValue
	}
	if err != nil {
		return false, invalidBoolean
	}
	return value, ""
}
