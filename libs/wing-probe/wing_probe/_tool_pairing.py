"""每条助手消息与紧随其后的工具结果组成一批。

网关允许工具并发完成，按调用下标装配结果后与助手消息一起提交，
见 ``gateway/internal/turn/tools.go`` 的 ``executeTools`` 和 ``turn.go`` 的 ``run``。
"""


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
        # result() 只登记本批每个 ID 的首个结果。缺项已单报，只比较已配对项的相对顺序。
        expected = (key for key in self.calls if key in self.results)
        for want, (got, where) in zip(expected, self.results.items()):
            if want != got:
                self.problems.append(
                    f"{where}: tool results out of order "
                    f"(expected {want!r}, got {got!r})"
                )
                break
        self.calls.clear()
        self.results.clear()
