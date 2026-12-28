package scalar

import (
	"encoding/json"
	"strconv"
	"strings"
	"testing"
)

func TestExactInteger(t *testing.T) {
	huge := strings.Repeat("9", 5000)
	for _, tc := range []struct {
		raw, digits string
		err         error
	}{
		{"-10.0e-1", "-1", nil}, {"0.0090e+03", "9", nil}, {"0e+" + huge, "0", nil},
		{huge + ".0", huge, nil}, {"1.0e" + huge, "", strconv.ErrRange}, {"1.0e-" + huge, "", ErrFraction},
		{"1e19", "10000000000000000000", nil}, {"1e20", "", strconv.ErrRange},
		{"-0.0090e+2", "", ErrFraction}, {"3.000000000000000000001", "", ErrFraction},
		{"[1]", "", strconv.ErrSyntax}, {"null", "", strconv.ErrSyntax},
	} {
		got, err := Integer(tc.raw, 19)
		if got != tc.digits || err != tc.err {
			t.Errorf("%.40s -> %.40s, %v", tc.raw, got, err)
		}
	}
}

func TestIntegerText(t *testing.T) {
	for input, want := range map[string]string{" -0_0.00 ": "0", " +00_123.0 ": "123", "-0001": "-1", "-0_0_9": "-9"} {
		if got, err := IntegerText(input); err != nil || got != want {
			t.Errorf("%q -> %q, %v", input, got, err)
		}
	}
	for _, input := range []string{"  ", "1_", "--1", "2__0", "1e2", "1.0_0", "4.1"} {
		if _, err := IntegerText(input); err != strconv.ErrSyntax {
			t.Errorf("%q -> %v", input, err)
		}
	}
}

func TestBooleanInput(t *testing.T) {
	for input, want := range map[string]bool{`true`: true, `false`: false, `"Yes"`: true, `"OFF"`: false, `-0.0`: false, `0.01e2`: true} {
		if got, err := Bool(json.RawMessage(input)); err != nil || got != want {
			t.Errorf("%q -> %v, %v", input, got, err)
		}
	}
	for _, input := range []string{`null`, `""`, `"on "`, `{}`, `-1`, `1.00000000000000001`, `1e-999`, `1e999`} {
		if _, err := Bool(json.RawMessage(input)); err == nil {
			t.Errorf("accepted %q", input)
		}
	}
}
