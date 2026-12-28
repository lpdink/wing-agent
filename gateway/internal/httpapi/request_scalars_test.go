package httpapi

import (
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/gorilla/websocket"
)

func TestMediaIntegerPreservesExactDecimalValues(t *testing.T) {
	for _, tc := range []struct {
		token string
		want  mediaInteger
		issue string
	}{
		{`1`, 1, ""}, {`1.0`, 1, ""}, {`10e-1`, 1, ""}, {`-0.0`, 0, ""}, {`1e-400`, 0, invalidFraction},
		{`9007199254740993`, 9007199254740993, ""}, {`9007199254740993.0`, 9007199254740993, ""},
		{`90071992547409930e-1`, 9007199254740993, ""}, {`1.000000000000000000000001`, 0, invalidFraction},
		{`9223372036854775808`, 9223372036854775807, ""}, {`-9223372036854775809`, -9223372036854775808, ""},
		{`true`, 0, invalidInteger}, {`false`, 0, invalidInteger}, {`" 1_000.0 "`, 1000, ""},
		{`"9007199254740993"`, 9007199254740993, ""}, {`"9223372036854775808"`, 9223372036854775807, ""},
		{`null`, 0, invalidInteger}, {`[]`, 0, invalidInteger}, {`1.5`, 0, invalidFraction},
		{`1e400`, 0, "Input should be a finite number"}, {`9223372036854775808.0`, 0, integerTooLarge},
		{`-9223372036854775808.0`, -9223372036854775808, ""},
		{`"1e0"`, 0, invalidIntegerText}, {`"1.0_0"`, 0, invalidIntegerText},
		{`"` + strings.Repeat("9", 4301) + `"`, 0, integerTooLarge},
	} {
		var got mediaInteger
		err := json.Unmarshal([]byte(tc.token), &got)
		issue := ""
		if err != nil {
			issue = err.Error()
		}
		if issue != tc.issue || got != tc.want {
			t.Errorf("input %q: value %d, error %q, want %d, %q", tc.token[:min(len(tc.token), 60)], got, issue, tc.want, tc.issue)
		}
	}
}

func TestHTTPAndWebSocketMediaShareIntegerCoercion(t *testing.T) {
	posted := make(chan Message, 4)
	s, server := testServer(t, Options{Sessions: wireSessions{posted: posted}})
	ws := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	invalid := `{"session_id":"s","content":"look","request_id":"invalid","media":[{"id":"x","mime":"image/png","bytes":67,"width":1.00000000000000001,"height":1}]}`
	if err := ws.WriteMessage(websocket.TextMessage, []byte(invalid)); err != nil {
		t.Fatal(err)
	}
	var rejected ErrorFrame
	readWS(t, ws, &rejected)
	if rejected.Type != "error" || rejected.Message != invalidFraction || len(posted) != 0 {
		t.Fatalf("fraction reached session: %+v", rejected)
	}
	for _, width := range []string{`1.0`, `"1"`} {
		body := fmt.Sprintf(`{"session_id":"s","content":"look","request_id":"media-ref","media":[{"id":"x","mime":"image/png","bytes":"67","width":%s,"height":1e0}]}`, width)
		r := httptest.NewRequest("POST", "/api/session/send", strings.NewReader(body))
		r.Header.Set("Content-Type", "application/json")
		reply := httptest.NewRecorder()
		s.ServeHTTP(reply, r)
		if reply.Code != 400 || !strings.Contains(reply.Body.String(), "test rejection") {
			t.Fatalf("expected application response to HTTP media: %d %s", reply.Code, reply.Body)
		}
		if err := ws.WriteMessage(websocket.TextMessage, []byte(body)); err != nil {
			t.Fatal(err)
		}
		var ack ErrorFrame
		readWS(t, ws, &ack)
		if ack.Status != 400 || ack.SessionID != "s" || ack.RequestID != "media-ref" {
			t.Fatalf("expected correlated application response to WS media: %+v", ack)
		}
		httpMessage, wsMessage := <-posted, <-posted
		for _, msg := range []Message{httpMessage, wsMessage} {
			if len(msg.Media) != 1 || msg.Media[0].Bytes != 67 || msg.Media[0].Width != 1 || msg.Media[0].Height != 1 {
				t.Fatalf("incorrect decoded media: %+v", msg.Media)
			}
		}
	}
}

func TestArchiveBooleanFormsAndValidationDetails(t *testing.T) {
	for _, tc := range []struct {
		token string
		flag  bool
		issue string
	}{
		{"", true, ""}, {`true`, true, ""}, {`false`, false, ""},
		{`"true"`, true, ""}, {`"OFF"`, false, ""}, {`"YeS"`, true, ""},
		{`"N"`, false, ""}, {`"1"`, true, ""}, {`"0"`, false, ""},
		{`1`, true, ""}, {`0`, false, ""}, {`1.0`, true, ""}, {`0e5`, false, ""},
		{`null`, false, invalidBoolean}, {`[]`, false, invalidBoolean}, {`1.5`, false, invalidBoolean},
		{`2`, false, invalidBooleanValue}, {`2.0`, false, invalidBooleanValue},
		{`"1.0"`, false, invalidBooleanValue}, {`" true "`, false, invalidBooleanValue},
		{`9223372036854775808`, false, invalidBoolean}, {`1e400`, false, invalidBoolean},
		{`1e-400`, false, invalidBoolean}, {`1.000000000000000001`, false, invalidBoolean},
	} {
		body := `{"session_id":"s"}`
		if tc.token != "" {
			body = `{"session_id":"s","archived":` + tc.token + `}`
		}
		r := httptest.NewRequest("POST", "/api/session/archive", strings.NewReader(body))
		r.Header.Set("Content-Type", "application/json")
		req, err := DecodeArchiveRequest(httptest.NewRecorder(), r)
		if tc.issue == "" {
			if err != nil || req.Archived != tc.flag || req.SessionID != "s" {
				t.Errorf("archive %s: request %+v, error %v", body, req, err)
			}
		} else if e, ok := err.(*Error); !ok || e.Status != 422 || e.Detail != tc.issue {
			t.Errorf("archive %s: error %v, want 422 %q", body, err, tc.issue)
		}
	}
}

func TestQueryIntRejectsOverflowAtMachineBound(t *testing.T) {
	const maxValue = int(^uint(0) >> 1)
	for _, tc := range []struct {
		input  string
		value  int
		detail string
	}{
		{fmt.Sprint(maxValue), maxValue, ""},
		{fmt.Sprint(uint64(maxValue) + 1), 0, fmt.Sprintf("Input should be less than or equal to %d", maxValue)},
		{"-9999999999999999999999", 0, "Input should be greater than or equal to 0"},
		{"1.00000000000000001", 0, invalidIntegerText},
		{" +0_1.00 ", 1, ""},
	} {
		if got, detail := QueryInt(tc.input, 0, maxValue); got != tc.value || detail != tc.detail {
			t.Errorf("%q -> %d, %q", tc.input, got, detail)
		}
	}
}
