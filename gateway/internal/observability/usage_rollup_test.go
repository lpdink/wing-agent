package observability

import (
	"reflect"
	"testing"
	"time"
)

func TestAuditPreservesFactsAndInvalidatesRollupOnProjectionFailure(t *testing.T) {
	at := time.Now()
	ledger, path := openLedger(t, at)
	ctx := t.Context()
	if err := ledger.EnsureUsageRollup(ctx, false); err != nil {
		t.Fatal(err)
	}
	writeSQL(t, ledger, `CREATE TRIGGER block_projection BEFORE INSERT ON usage_rollup
		BEGIN SELECT RAISE(ROLLBACK, 'forced projection rollback'); END`)
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "human", SenderKind: ptr("user")})
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "human", SenderKind: ptr("user"), ToolCallID: ptr("ask")})
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "agent", SenderKind: ptr("agent"), OriginSessionID: ptr("human")})
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at}, Model: "", PromptTokens: 29})
	requireRows(t, path, "SELECT built FROM usage_rollup_meta WHERE id = 1", [][]any{{int64(0)}})
	requireRows(t, path, "SELECT COUNT(*) FROM usage_rollup", [][]any{{int64(0)}})
	requireRows(t, path, "SELECT sender_kind, origin_session_id, tool_call_id FROM audit_user_message ORDER BY id", [][]any{
		{"user", nil, nil}, {"user", nil, "ask"}, {"agent", "human", nil},
	})
	query := UsageQuery{Since: ptr("all"), GroupBy: ptr(ByOrigin)}
	live, err := ledger.Report(ctx, query, nil)
	if err != nil || live.Totals != (Measures{Sessions: 2, UserMessages: 2, HumanMessages: 1, LLMCalls: 1, PromptTokens: 29}) {
		t.Fatalf("live audit fallback: %+v, %v", live, err)
	}
	writeSQL(t, ledger, "DROP TRIGGER block_projection")
	rolled, err := ledger.Report(ctx, query, nil)
	if err != nil || !reflect.DeepEqual(live, rolled) {
		t.Fatalf("rollup after recovery: %+v, live %+v, %v", rolled, live, err)
	}
	requireRows(t, path, "SELECT SUM(user_messages), SUM(human_messages), SUM(llm_calls) FROM usage_rollup", [][]any{{int64(2), int64(1), int64(1)}})
	if err := ledger.EnsureUsageRollup(ctx, true); err != nil {
		t.Fatal(err)
	}
	rebuilt, err := ledger.Report(ctx, query, nil)
	if err != nil || !reflect.DeepEqual(rolled, rebuilt) {
		t.Fatalf("forced rollup differs: %+v, %v", rebuilt, err)
	}
}
