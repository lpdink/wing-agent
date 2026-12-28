"""Keep Probe's history checks in sync with the Go event registry."""

import json

from _repo_support import REPO_ROOT
from wing_probe.history.invariants import DELTA_EVENT_TYPES, TRANSIENT_EVENT_TYPES


def test_probe_transient_events_match_gateway_policy() -> None:
    # conversation/history_contract_test.go checks every policy against eventSchemas.
    fixture = REPO_ROOT / "gateway/internal/conversation/testdata/history_contract.json"
    policies = json.loads(fixture.read_text(encoding="utf-8"))["event_policy"]
    transient = set()
    for name, policy in policies.items():
        assert isinstance(policy["persist"], bool), name
        if not policy["persist"]:
            transient.add(name)
    assert transient
    assert TRANSIENT_EVENT_TYPES == transient


def test_streaming_deltas_are_a_strict_subset_of_transient_events() -> None:
    assert DELTA_EVENT_TYPES == {"text", "reasoning", "tool_call_stream"}
    assert DELTA_EVENT_TYPES < TRANSIENT_EVENT_TYPES
