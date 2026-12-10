"""Discover aliases and display metadata. OpenSSH evaluates connection options."""

from __future__ import annotations

import glob
import hashlib
import re
import shlex
from dataclasses import dataclass, field
from fnmatch import fnmatchcase
from pathlib import Path

from wing.common.logger import log
from wing.config import FleetConfig, FleetHostConfig

LOCAL_ALIAS = "local"
_ALIAS = re.compile(r"[A-Za-z0-9_.][A-Za-z0-9_.-]*")
_DIRECTIVE = re.compile(r"\s*([A-Za-z]+)(?:\s*=\s*|\s+)(.*)")


@dataclass(frozen=True, slots=True)
class HostSpec:
    alias: str
    hostname: str
    user: str | None
    port: int
    hostname_override: str | None = None
    user_override: str | None = None
    api_key: str | None = field(default=None, repr=False)
    ssh_revision: str = ""


@dataclass
class _Directive:
    name: str
    args: list[str]
    includes: list[list[_Directive]] = field(default_factory=list)


def _read(
    path: Path,
    root: Path,
    parents: tuple[Path, ...],
    sources: dict[Path, str],
) -> list[_Directive]:
    try:
        path = path.resolve()
        if path in parents or len(parents) > 16:
            return []
        text = path.read_text(encoding="utf-8", errors="replace")
    except (OSError, RuntimeError) as exc:
        if not isinstance(exc, FileNotFoundError):
            log.warning(f"Could not read SSH config {path}: {exc}")
        return []

    sources[path] = text
    directives = []
    for line in text.splitlines():
        match = _DIRECTIVE.fullmatch(line)
        if match is None:
            continue
        name, value = match.groups()
        name = name.lower()
        if name not in {"host", "hostname", "user", "match", "include"}:
            continue
        try:
            args = shlex.split(value, comments=True)
        except ValueError:
            continue
        directive = _Directive(name, args)
        if name == "include":
            for pattern in args:
                try:
                    include = Path(pattern).expanduser()
                    paths = sorted(glob.glob(str(root / include)))
                except (OSError, RuntimeError):
                    continue
                for included in paths:
                    directive.includes.append(
                        _read(Path(included), root, (*parents, path), sources)
                    )
        directives.append(directive)
    return directives


def _aliases(directives: list[_Directive]) -> set[str]:
    aliases: set[str] = set()
    in_match = False
    for directive in directives:
        if directive.name == "host":
            in_match = False
            aliases.update(
                alias
                for alias in directive.args
                if _ALIAS.fullmatch(alias) and _matches_host(alias, directive.args)
            )
        elif directive.name == "match":
            in_match = True
        elif directive.name == "include" and not in_match:
            for included in directive.includes:
                aliases.update(_aliases(included))
    return aliases - {LOCAL_ALIAS, ".", ".."}


def _matches_host(alias: str, patterns: list[str]) -> bool:
    # OpenSSH Host matching uses * and ? with negation and ignores case.
    def matches(pattern: str) -> bool:
        return fnmatchcase(alias.lower(), pattern.lower().replace("[", "[[]"))

    return any(matches(p) for p in patterns if not p.startswith("!")) and not any(
        matches(p[1:]) for p in patterns if p.startswith("!")
    )


def _metadata(directives: list[_Directive], alias: str, values: dict[str, str]) -> None:
    active = True
    for directive in directives:
        if directive.name == "host":
            active = _matches_host(alias, directive.args)
        elif directive.name == "match":
            # Match can execute commands. Leave its evaluation to the actual SSH connection.
            active = False
        elif active and directive.name == "include":
            for included in directive.includes:
                _metadata(included, alias, values)
        elif active and directive.args:
            values.setdefault(directive.name, directive.args[0])


def discover_hosts(path: Path, config: FleetConfig) -> list[HostSpec]:
    """Read explicit aliases with a HostName (or a configured override)."""
    sources: dict[Path, str] = {}
    directives = _read(path, path.parent, (), sources)
    revision = hashlib.sha256(repr(sources).encode()).hexdigest()
    hosts = []
    for alias in sorted(_aliases(directives)):
        if config.include and not any(fnmatchcase(alias, p) for p in config.include):
            continue
        if any(fnmatchcase(alias, p) for p in config.exclude):
            continue
        override = config.hosts.get(alias) or FleetHostConfig()
        values: dict[str, str] = {}
        _metadata(directives, alias, values)
        hostname = override.hostname or values.get("hostname")
        if not hostname:
            continue
        hosts.append(
            HostSpec(
                alias=alias,
                hostname=hostname.replace("%h", alias)
                if hostname != override.hostname
                else hostname,
                user=override.user or values.get("user"),
                port=override.port or config.remote_port,
                hostname_override=override.hostname,
                user_override=override.user,
                api_key=override.api_key or None,
                ssh_revision=revision,
            )
        )
    return hosts
