package httpapi

import (
	"encoding/json"
	"errors"
	"math"
	"strconv"
	"strings"
)

const (
	invalidInteger      = "Input should be a valid integer"
	invalidIntegerText  = invalidInteger + ", unable to parse string as an integer"
	integerTooLarge     = "Unable to parse input string as an integer, exceeded maximum size"
	invalidFraction     = invalidInteger + ", got a number with a fractional part"
	invalidBooleanValue = invalidBoolean + ", unable to interpret input"
)

// scalarValidationError carries a public validation detail verbatim.
type scalarValidationError string

func (e scalarValidationError) Error() string { return string(e) }

// mediaInteger is used only by the inbound MediaRef DTO. Integer tokens and
// decimal strings keep their integer precision. JSON fractional and exponent
// tokens take the same binary64 conversion as the Python JSON parser.
type mediaInteger int64

func (n *mediaInteger) UnmarshalJSON(raw []byte) error {
	text := string(raw)
	switch text {
	case "true":
		*n = 1
		return nil
	case "false":
		*n = 0
		return nil
	}
	if strings.HasPrefix(text, `"`) {
		var value string
		if err := json.Unmarshal(raw, &value); err != nil {
			return scalarValidationError(invalidIntegerText)
		}
		decimal, issue := mediaIntegerText(value)
		if issue != "" {
			return scalarValidationError(issue)
		}
		text = decimal
	} else if strings.ContainsAny(text, ".eE") {
		value, issue := integerFromJSONFloat(text)
		if issue != "" {
			return scalarValidationError(issue)
		}
		*n = mediaInteger(value)
		return nil
	}
	value, err := strconv.ParseInt(text, 10, 64)
	if err != nil && !errors.Is(err, strconv.ErrRange) {
		return scalarValidationError(invalidInteger)
	}
	// strconv returns the nearest signed bound on overflow. Both bounds are
	// outside the session's media limits, so the existing range check rejects
	// them in its normal order without admitting any rounded integer.
	*n = mediaInteger(value)
	return nil
}

func mediaIntegerText(text string) (string, string) {
	text = strings.TrimSpace(text)
	if !queryIntegerSyntax.MatchString(text) {
		return "", invalidIntegerText
	}
	integer, _, _ := strings.Cut(text, ".")
	clean := strings.ReplaceAll(integer, "_", "")
	digits := strings.TrimLeft(strings.TrimPrefix(strings.TrimPrefix(clean, "+"), "-"), "0")
	if len(digits) > 4300 {
		return "", integerTooLarge
	}
	return clean, ""
}

func integerFromJSONFloat(text string) (int64, string) {
	value, err := strconv.ParseFloat(text, 64)
	if math.IsInf(value, 0) || math.IsNaN(value) {
		return 0, "Input should be a finite number"
	}
	if err != nil {
		return 0, invalidInteger
	}
	if math.Trunc(value) != value {
		return 0, invalidFraction
	}
	if math.Abs(value) >= 0x1p63 {
		return 0, integerTooLarge
	}
	return int64(value), ""
}

func decodeModelBoolean(raw json.RawMessage) (bool, string) {
	text := string(raw)
	switch text {
	case "true":
		return true, ""
	case "false":
		return false, ""
	}
	if strings.HasPrefix(text, `"`) {
		var value string
		if err := json.Unmarshal(raw, &value); err != nil {
			return false, invalidBoolean
		}
		switch strings.ToLower(value) {
		case "1", "t", "true", "y", "yes", "on":
			return true, ""
		case "0", "f", "false", "n", "no", "off":
			return false, ""
		default:
			return false, invalidBooleanValue
		}
	}
	var number int64
	if strings.ContainsAny(text, ".eE") {
		var issue string
		number, issue = integerFromJSONFloat(text)
		if issue != "" {
			return false, invalidBoolean
		}
	} else {
		var err error
		number, err = strconv.ParseInt(text, 10, 64)
		if err != nil {
			return false, invalidBoolean
		}
	}
	switch number {
	case 0:
		return false, ""
	case 1:
		return true, ""
	default:
		return false, invalidBooleanValue
	}
}
