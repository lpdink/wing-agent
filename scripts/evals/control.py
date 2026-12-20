"""Control the public wing CLI and classify harness failures."""

from __future__ import annotations

import json
import os
import subprocess
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True, slots=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str


class CliControl:
    def __init__(
        self,
        wing: Path,
        environment: dict[str, str],
        command_prefix: list[str] | None = None,
    ) -> None:
        self.wing = wing
        self.environment = environment
        self.command_prefix = command_prefix or []

    def _run(self, args: list[str], timeout: float) -> CommandResult:
        try:
            completed = subprocess.run(
                [*self.command_prefix, str(self.wing), *args],
                env=self.environment,
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            raise TimeoutError("cli_deadline") from exc
        return CommandResult(completed.returncode, completed.stdout, completed.stderr)

    def run(
        self, prompt: str, model: str, tools: tuple[str, ...], timeout: float
    ) -> str:
        result = self._run(
            [
                "run",
                "--prompt",
                prompt,
                "--model",
                model,
                "--tools",
                ",".join(tools),
                "--no-notify",
                "--json",
            ],
            timeout,
        )
        if result.returncode != 0:
            raise RuntimeError(result.stderr.strip() or "gateway_start_failed")
        try:
            payload = json.loads(result.stdout)
            return str(payload["session_id"])
        except (KeyError, json.JSONDecodeError) as exc:
            raise RuntimeError("gateway_invalid_run_response") from exc

    def wait(self, session_id: str, timeout: float) -> CommandResult:
        return self._run(
            ["wait", session_id, "--timeout", str(timeout), "--json"], timeout + 2
        )

    def info(self, session_id: str, timeout: float = 10) -> dict[str, object]:
        result = self._run(["info", session_id, "--json"], timeout)
        if result.returncode != 0:
            raise RuntimeError(result.stderr.strip() or "gateway_info_failed")
        return json.loads(result.stdout)

    def interrupt(self, session_id: str, timeout: float = 10) -> CommandResult:
        return self._run(["interrupt", session_id, "--json"], timeout)


def classify_provider_error(status_code: int) -> tuple[str, str]:
    if status_code >= 500:
        return "harness_failure", f"provider_http_{status_code}"
    return "task_failure", f"provider_http_{status_code}"


def classify_gateway_error(message: str) -> tuple[str, str]:
    if "does not exist" in message or "missing" in message:
        return "harness_failure", "gateway_start_failed"
    return "harness_failure", "gateway_error"


def cli_environment(
    *, wing_home: Path, sessions: Path, gateway_url: str | None = None
) -> dict[str, str]:
    environment = os.environ.copy()
    environment.update(
        {"WING_HOME": str(wing_home), "WING_SESSIONS_PATH": str(sessions)}
    )
    if gateway_url:
        environment["WING_GATEWAY_URL"] = gateway_url
    return environment
