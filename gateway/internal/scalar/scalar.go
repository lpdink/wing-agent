// Package scalar parses the scalar forms used in requests and stored session fields.
package scalar

import (
	"encoding/json"
	"errors"
	"regexp"
	"strconv"
	"strings"
)

var (
	ErrFraction     = errors.New("number has a fractional part")
	ErrBooleanValue = errors.New("unrecognized boolean value")
	integerText     = regexp.MustCompile(`^[+-]?[0-9]+(_[0-9]+)*(\.0+)?$`)
)

// IntegerText accepts decimal form fields with optional digit separators and zero fraction.
func IntegerText(text string) (string, error) {
	text = strings.TrimSpace(text)
	if !integerText.MatchString(text) {
		return "", strconv.ErrSyntax
	}
	integer, _, _ := strings.Cut(text, ".")
	integer = strings.ReplaceAll(integer, "_", "")
	return signedDigits(strings.TrimLeft(integer, "+-0"), integer[0] == '-'), nil
}

func signedDigits(digits string, negative bool) string {
	if digits == "" {
		return "0"
	}
	if negative {
		return "-" + digits
	}
	return digits
}

// Integer returns the exact decimal digits of an already syntax-checked JSON
// token. Bound exponent expansion independently of the input length.
func Integer(token string, maxPadding int) (string, error) {
	if len(token) == 0 || (token[0] != '-' && (token[0] < '0' || token[0] > '9')) {
		return "", strconv.ErrSyntax
	}
	if !strings.ContainsAny(token, ".eE") {
		return token, nil
	}
	mantissa, negative := strings.CutPrefix(token, "-")
	var exponent int64
	if i := strings.IndexAny(mantissa, "eE"); i >= 0 {
		// ParseInt saturates on overflow. Either extreme is outside the input span.
		exponent, _ = strconv.ParseInt(mantissa[i+1:], 10, 64)
		mantissa = mantissa[:i]
	}
	whole, fraction, _ := strings.Cut(mantissa, ".")
	digits := strings.TrimLeft(whole+fraction, "0")
	if digits == "" {
		return "0", nil
	}
	scale := int64(len(fraction))
	switch {
	case exponent > scale+int64(maxPadding):
		return "", strconv.ErrRange
	case exponent > scale:
		digits += strings.Repeat("0", int(exponent-scale))
	case exponent < scale:
		if exponent <= scale-int64(len(digits)) {
			return "", ErrFraction
		}
		end := len(digits) - int(scale-exponent)
		if strings.TrimRight(digits[end:], "0") != "" {
			return "", ErrFraction
		}
		digits = digits[:end]
	}
	return signedDigits(digits, negative), nil
}

// Int64 parses an already syntax-checked JSON number without passing through float64.
func Int64(token string) (int64, error) {
	digits, err := Integer(token, 19)
	if err != nil {
		return 0, err
	}
	return strconv.ParseInt(digits, 10, 64)
}

func BoolText(text string) (bool, error) {
	switch strings.ToLower(text) {
	case "1", "t", "true", "y", "yes", "on":
		return true, nil
	case "0", "f", "false", "n", "no", "off":
		return false, nil
	default:
		return false, ErrBooleanValue
	}
}

// Bool accepts a JSON boolean, an explicit text flag or an exact numeric zero or one.
func Bool(raw json.RawMessage) (bool, error) {
	if len(raw) > 0 && raw[0] == '"' {
		var text string
		if err := json.Unmarshal(raw, &text); err != nil {
			return false, err
		}
		return BoolText(text)
	}
	switch string(raw) {
	case "true":
		return true, nil
	case "false":
		return false, nil
	}
	n, err := Int64(string(raw))
	if err != nil {
		return false, err
	}
	if n != 0 && n != 1 {
		return false, ErrBooleanValue
	}
	return n == 1, nil
}
