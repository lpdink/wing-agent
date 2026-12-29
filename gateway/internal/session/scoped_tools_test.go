package session

import (
	"slices"
	"testing"
)

func TestScopedBatchReleasesPromptWhileSuccessorsWait(t *testing.T) {
	q := newInbox()
	for _, id := range []string{"first", "second", "ordinary", "another"} {
		in := Input{Content: id, RequestID: id}
		if id == "first" || id == "second" {
			in.scope = &promptTools{requestID: id}
		}
		if err := q.enqueue(in); err != nil {
			t.Fatal(err)
		}
	}
	q.beginBatch()
	q.restoreBatch()
	for _, id := range []string{"first", "second"} {
		backing := q.queued
		batch := q.beginBatch()
		if len(batch) != 1 || batch[0].scope.requestID != id || !slices.Equal(q.commit(), []string{id}) {
			t.Fatalf("unexpected batch: %+v", batch)
		}
		if backing[0].scope != nil || batch[0].scope == nil {
			t.Fatal("the turn alone must retain the committed prompt's tools")
		}
	}
	q.beginBatch()
	if ids := q.commit(); !slices.Equal(ids, []string{"ordinary", "another"}) {
		t.Fatalf("ordinary inputs no longer batch together: %v", ids)
	}
}
