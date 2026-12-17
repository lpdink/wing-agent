"""Discover aliases and display metadata. OpenSSH evaluates connection options."""

from __future__ import annotations

import getpass
import glob
import hashlib
import os
import re
import shlex
from collections.abc import Iterator
from dataclasses import dataclass, field
from fnmatch import fnmatchcase
from heapq import merge
from pathlib import Path

from wing.common.logger import log
from wing.config import FleetConfig, FleetHostConfig

LOCAL_ALIAS = "local"
_ALIAS = re.compile(r"[A-Za-z0-9_.][A-Za-z0-9_.-]*")
_DIRECTIVE = re.compile(r"\s*([A-Za-z][A-Za-z0-9]*)(?:\s*=\s*|\s+)(.*)")
_ENV = re.compile(r"\$\{([^}]+)\}")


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
    includes: list[_Directives] = field(default_factory=list)


@dataclass
class _Directives:
    all: list[_Directive] = field(default_factory=list)
    common: list[int] = field(default_factory=list)
    exact: dict[str, list[int]] = field(default_factory=dict)

    def for_alias(self, alias: str) -> Iterator[_Directive]:
        if not self.exact:
            return iter(self.all)
        exact = self.exact.get(alias.lower(), ())
        # Bucket positions increase in file order so merge preserves option precedence and ssh_revision.
        positions = (
            merge(self.common, exact) if self.common and exact else self.common or exact
        )
        return (self.all[position] for position in positions)


def _read(path: Path, root: Path, parents: tuple[Path, ...]) -> _Directives:
    directives = _Directives()
    try:
        path = path.resolve()
        if path in parents or len(parents) > 16:
            return directives
        text = path.read_text(encoding="utf-8", errors="replace")
    except (OSError, RuntimeError) as exc:
        if not isinstance(exc, FileNotFoundError):
            log.warning(f"Could not read SSH config {path}: {exc}")
        return directives

    positions = directives.common
    for line in text.splitlines():
        match = _DIRECTIVE.fullmatch(line)
        if match is None:
            continue
        name, value = match.groups()
        try:
            args = shlex.split(value, comments=True)
        except ValueError:
            continue
        directive = _Directive(name.lower(), args)
        # Host and Match recompute activation from the enclosing file's state.
        if directive.name in {"host", "match"}:
            positions = directives.common
            # _ALIAS excludes glob metacharacters and Host matching compares lowercase aliases.
            if (
                directive.name == "host"
                and len(args) == 1
                and _ALIAS.fullmatch(args[0])
            ):
                positions = directives.exact.setdefault(args[0].lower(), [])
        elif directive.name == "include":
            for pattern in args:
                try:
                    expanded = _ENV.sub(lambda m: os.environ[m[1]], pattern)
                    include = Path(expanded).expanduser()
                    paths = sorted(glob.glob(str(root / include)))
                except (KeyError, OSError, RuntimeError):
                    continue
                for included in paths:
                    directive.includes.append(
                        _read(Path(included), root, (*parents, path))
                    )
        positions.append(len(directives.all))
        directives.all.append(directive)
    return directives


def _aliases(directives: _Directives) -> set[str]:
    aliases: set[str] = set()
    for directive in directives.all:
        if directive.name == "host":
            aliases.update(
                alias
                for alias in directive.args
                if _ALIAS.fullmatch(alias) and _matches_host(alias, directive.args)
            )
        elif directive.name == "include":
            for included in directive.includes:
                aliases.update(_aliases(included))
    return aliases - {LOCAL_ALIAS, ".", ".."}


def _matches_host(
    value: str, patterns: list[str], *, case_sensitive: bool = False
) -> bool:
    def matches(pattern: str) -> bool:
        if not case_sensitive:
            pattern = pattern.lower()
        candidate = value if case_sensitive else value.lower()
        return fnmatchcase(candidate, pattern.replace("[", "[[]"))

    return any(matches(p) for p in patterns if not p.startswith("!")) and not any(
        matches(p[1:]) for p in patterns if p.startswith("!")
    )


def _match(
    args: list[str], alias: str, values: dict[str, str], local_user: str
) -> bool | None:
    """Evaluate static criteria. None means SSH must evaluate the remaining condition."""
    fields = {
        "host": values.get("hostname", alias).replace("%h", alias),
        "originalhost": alias,
        "user": values.get("user", local_user),
        "localuser": local_user,
        "tagged": values.get("tag", ""),
    }
    state: bool | None = True
    arguments = iter(args)
    for raw in arguments:
        condition = raw.removeprefix("!").lower()
        if condition == "all":
            matched = True
        elif condition in {"canonical", "final"}:
            matched = None
        else:
            patterns = next(arguments, "")
            matched = (
                _matches_host(
                    fields[condition],
                    patterns.split(","),
                    case_sensitive=condition in {"user", "localuser", "tagged"},
                )
                if condition in fields
                else None
            )
        if matched is None:
            state = None
        elif matched == raw.startswith("!"):
            return False
    return state


@dataclass
class _Effective:
    values: dict[str, str]
    local_user: str
    declared: bool = False
    options: list[tuple[str, list[str]]] = field(default_factory=list)

    def read(
        self, directives: _Directives, alias: str, enclosing: bool | None = True
    ) -> None:
        active = enclosing
        for directive in directives.for_alias(alias):
            name, args = directive.name, directive.args
            if name == "host":
                active = enclosing if _matches_host(alias, args) else False
                if active and any(p.lower() == alias.lower() for p in args):
                    self.declared = True
            elif name == "match":
                condition = _match(args, alias, self.values, self.local_user)
                active = (
                    False
                    if enclosing is False or condition is False
                    else (None if enclosing is None or condition is None else True)
                )
                if active is None:
                    self.options.append((name, args))
            elif active is not False and name == "include":
                for included in directive.includes:
                    self.read(included, alias, active)
            elif active is not False and args:
                self.options.append((name, args))
                if active:
                    self.values.setdefault(name, args[0])


def discover_hosts(path: Path, config: FleetConfig) -> list[HostSpec]:
    """Read explicit aliases with a statically known HostName or a configured override."""
    directives = _read(path, path.parent, ())
    aliases = _aliases(directives)
    if not aliases:
        return []
    local_user = getpass.getuser()
    hosts = []
    for alias in sorted(aliases):
        if config.include and not any(fnmatchcase(alias, p) for p in config.include):
            continue
        if any(fnmatchcase(alias, p) for p in config.exclude):
            continue
        override = config.hosts.get(alias) or FleetHostConfig()
        effective = _Effective(
            {
                name: value
                for name, value in {
                    "hostname": override.hostname,
                    "user": override.user,
                }.items()
                if value is not None
            },
            local_user,
        )
        effective.read(directives, alias)
        hostname = effective.values.get("hostname")
        if not effective.declared or not hostname:
            continue
        hosts.append(
            HostSpec(
                alias=alias,
                hostname=hostname.replace("%h", alias),
                user=effective.values.get("user"),
                port=override.port or config.remote_port,
                hostname_override=override.hostname,
                user_override=override.user,
                api_key=override.api_key or None,
                ssh_revision=hashlib.sha256(
                    repr(effective.options).encode()
                ).hexdigest(),
            )
        )
    return hosts
