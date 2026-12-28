package cacheledger

import (
	"encoding/json"
	"testing"
)

func TestSummaryEncodesRatesAsJSONFloats(t *testing.T) {
	cases := []struct {
		name  string
		calls []record
		want  [3]string
	}{
		{name: "zero denominator", want: [3]string{"null", "null", "null"}},
		{name: "cold", calls: []record{{CallRow: CallRow{Prompt: 320}}}, want: [3]string{"0.0", "0.0", "0.0"}},
		{name: "integral", calls: []record{{CallRow: CallRow{Prompt: 1, Cached: 1, Expected: new(int64(2)), Verdict: underdelivery}}}, want: [3]string{"2.0", "1.0", "1.0"}},
		{name: "rounded", calls: []record{{CallRow: CallRow{Prompt: 128, Cached: 1, Expected: new(int64(3)), Verdict: underdelivery}}}, want: [3]string{"0.023438", "0.007812", "0.015625"}},
		{name: "millionths", calls: []record{{CallRow: CallRow{Prompt: 1_000_000, Cached: 10, Expected: new(int64(19)), Verdict: underdelivery}}}, want: [3]string{"0.000019", "0.00001", "0.000009"}},
		{name: "beyond exact float integers", calls: []record{{CallRow: CallRow{Prompt: 1, Cached: 9007199254740993, Expected: new(int64(9007199254740995)), Verdict: underdelivery}}}, want: [3]string{"9007199254740995.0", "9007199254740993.0", "2.0"}},
		{name: "large integral", calls: []record{{CallRow: CallRow{Prompt: 1, Cached: 9_999_999_999_999_998, Expected: new(int64(10_000_000_000_000_000)), Verdict: underdelivery}}}, want: [3]string{"10000000000000000.0", "9999999999999998.0", "2.0"}},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			encoded, err := json.Marshal(summarize(test.calls))
			if err != nil {
				t.Fatal(err)
			}
			var actual map[string]json.RawMessage
			if err := json.Unmarshal(encoded, &actual); err != nil {
				t.Fatal(err)
			}
			for i, key := range []string{"theory_rate", "actual_rate", "provider_debt_rate"} {
				if string(actual[key]) != test.want[i] {
					t.Errorf("%s = %s, want %s", key, actual[key], test.want[i])
				}
			}
		})
	}
}
