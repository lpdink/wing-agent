package conversation

import "testing"

func TestModelOriginEscapesCanonicalSourceWithoutChangingHistory(t *testing.T) {
	text := "continue after wake"
	m := Message{
		Role: RoleUser, Content: &text, Sender: SenderWake,
		OriginSessionID: "源\u200dchild\u2028one\U000e0001",
	}
	if got := m.UserTextWithOrigin(); got != "[wing] comes from wing session: 源\\u200dchild\\u2028one\\U000e0001\n\n"+text {
		t.Fatal(got)
	}
	if got := ProjectMessage(m); got.Content != text || *got.OriginSessionID != m.OriginSessionID || got.Sender != SenderWake {
		t.Fatalf("history changed: %+v", got)
	}
}
