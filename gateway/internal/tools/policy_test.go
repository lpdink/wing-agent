package tools

import (
	"context"
	"testing"
	"time"
)

func TestPolicyToolInputsPreserveNumericLabelsAndZero(t *testing.T) {
	s := builtinsForTest(t, "AskUserQuestion")
	inv := Invocation{Ask: askFunc(func(_ context.Context, _ string, questions []Question, _ time.Duration) (string, error) {
		if len(questions) != 1 || questions[0].ID != "9007199254740993" || questions[0].MultiSelect || questions[0].Header != "1.234567890123456789" {
			t.Fatalf("questions: %+v", questions)
		}
		return "1.234567890123456789: accepted", nil
	})}
	const args = `{"questions":[{"question":"continue?","id":9007199254740993,"header":1.234567890123456789,"multiSelect":0.0e+42}]}`
	if r := execute(t, s, inv, "AskUserQuestion", args); !r.Success || r.Content != "accepted" {
		t.Fatalf("result: %+v", r)
	}
}
