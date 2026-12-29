"""One assistant message owns the following run of tool results."""


class ToolBatch:
    def __init__(self, problems: list[str]) -> None:
        self.problems = problems
        self.calls: dict[str, tuple[str, str]] = {}
        self.results: dict[str, str] = {}

    def result(self, call_id: str, where: str) -> None:
        if call_id not in self.calls:
            self.problems.append(
                f"{where} tool_call_id={call_id!r}: orphan (no preceding assistant tool_call)"
            )
        elif call_id in self.results:
            self.problems.append(
                f"{where} tool_call_id={call_id!r}: duplicate tool result "
                f"(already paired at {self.results[call_id]})"
            )
        else:
            self.results[call_id] = where

    def finish(self) -> None:
        for call_id, (where, name) in self.calls.items():
            if call_id not in self.results:
                self.problems.append(
                    f"{where} call {call_id!r} ({name}): missing paired tool message "
                    f"with tool_call_id={call_id!r}"
                )
        # Concurrent tools may finish in any order. The gateway commits in call order.
        expected = (key for key in self.calls if key in self.results)
        for want, got in zip(expected, self.results, strict=True):
            if want != got:
                self.problems.append(
                    f"{self.results[got]}: tool results out of order "
                    f"(expected {want!r}, got {got!r})"
                )
                break
        self.calls.clear()
        self.results.clear()
