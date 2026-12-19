"""Analyze memory text for FTS5 and retain offsets into the original text."""

import re
from collections.abc import Iterator
from dataclasses import dataclass

from .types import SUMMARY_LIMIT, InvalidMemory

_HAN = re.compile(
    r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff"
    r"\U00020000-\U0002ee5f\U0002f800-\U0002fa1f\U00030000-\U000323af]+"
)
_ATOM = re.compile(r"(?:\.\.?/|/|--?)?\w+(?:(?:[./-]|::)\w+)*(?:\+\+|#)?")
_COMPONENT = re.compile(r"[^\W_]+")
_ASCII_PART = re.compile(r"[A-Z]+(?=[A-Z][a-z])|[A-Z]?[a-z]+|[A-Z]+|[0-9]+")
_TERM_LIMIT = 32


@dataclass(frozen=True, slots=True)
class _Term:
    value: str
    start: int
    end: int


@dataclass(frozen=True, slots=True)
class _Atom:
    words: tuple[_Term, ...]
    exact: _Term | None = None
    punctuated: bool = False


def _token(value: str) -> str:
    folded = value.casefold()
    if folded.isascii() and folded.isalnum():
        return "a" + folded
    return "u" + folded.encode("utf-8").hex()


def _words(match: re.Match[str]) -> Iterator[_Term]:
    for component in _COMPONENT.finditer(match[0]):
        value = component[0]
        offset = match.start() + component.start()
        if value.isascii() and not (value.islower() and value.isalpha()):
            for part in _ASCII_PART.finditer(value):
                yield _Term(_token(part[0]), offset + part.start(), offset + part.end())
        else:
            yield _Term(_token(value), offset, offset + len(value))


def _symbols(text: str, start: int, end: int) -> Iterator[_Atom]:
    for match in _ATOM.finditer(text, start, end):
        words = tuple(_words(match))
        if not words:
            continue
        punctuated = not match[0].isalnum()
        exact = (
            _Term(_token(match[0]), match.start(), match.end())
            if punctuated or len(words) > 1
            else None
        )
        yield _Atom(words, exact, punctuated)


def _analyze(text: str) -> Iterator[_Atom]:
    start = 0
    for han in _HAN.finditer(text):
        yield from _symbols(text, start, han.start())
        for offset in range(han.start(), han.end() - 1):
            yield _Atom((_Term(_token(text[offset : offset + 2]), offset, offset + 2),))
        start = han.end()
    yield from _symbols(text, start, len(text))


def index_text(summary: str | None, content: str) -> tuple[str, str]:
    exact: list[str] = []
    words: list[str] = []
    for text in (summary or "", content):
        for atom in _analyze(text):
            if atom.exact is not None:
                exact.append(atom.exact.value)
            words.extend(term.value for term in atom.words)
    return " ".join(exact), " ".join(words)


@dataclass(frozen=True, slots=True)
class MatchStage:
    expression: str
    exact: frozenset[str]
    words: frozenset[str]


def _stage(
    exact: frozenset[str], words: frozenset[str], operator: str = "AND"
) -> MatchStage:
    clauses = [
        f'{column}:"{term}"'
        for column, terms in (("exact", exact), ("words", words))
        for term in sorted(terms)
    ]
    return MatchStage(f" {operator} ".join(clauses), exact, words)


def search_stages(text: str) -> tuple[MatchStage, ...]:
    if not 1 <= len(text) <= 512 or not text.strip() or "\0" in text:
        raise InvalidMemory("Memory search requires 1–512 characters of plain text.")
    try:
        text.encode("utf-8")
    except UnicodeError:
        raise InvalidMemory("Memory search requires valid UTF-8 text.") from None

    atoms = tuple(_analyze(text))
    exact = frozenset(atom.exact.value for atom in atoms if atom.exact is not None)
    words = frozenset(term.value for atom in atoms for term in atom.words)
    if not words:
        raise InvalidMemory(
            "No searchable words. Add a keyword or at least two adjacent Chinese characters."
        )
    if len(exact) + len(words) > _TERM_LIMIT:
        raise InvalidMemory("Too many search terms. Shorten the memory query.")

    stages: list[MatchStage] = []
    if exact:
        other_words = frozenset(
            term.value for atom in atoms if atom.exact is None for term in atom.words
        )
        stages.append(_stage(exact, other_words))
        if len(atoms) == 1 and atoms[0].punctuated and atoms[0].exact is not None:
            token = atoms[0].exact
            if text.strip() == text[token.start : token.end]:
                return tuple(stages)
    stages.append(_stage(frozenset(), words))
    if len(words) > 1:
        stages.append(_stage(frozenset(), words, "OR"))
    return tuple(stages)


def trace_excerpt(content: str, stage: MatchStage) -> str:
    first_line, newline, rest = content.partition("\n")
    heading = first_line.strip()
    if newline and 0 < len(heading) <= 64 and rest.strip():
        prefix, body = heading + " · ", rest
    else:
        prefix, body = "", content

    budget = SUMMARY_LIMIT - len(prefix)
    if len(body) <= budget:
        return prefix + body.strip()

    anchor = 0
    longest = 0
    for atom in _analyze(body):
        if atom.exact is not None and atom.exact.value in stage.exact:
            anchor = atom.exact.start
            break
        for term in atom.words:
            if term.value in stage.words and term.end - term.start > longest:
                longest = term.end - term.start
                anchor = term.start

    start = min(max(0, anchor - budget // 4), len(body) - budget + 1)
    end = start + budget - bool(start)
    if end < len(body):
        return prefix + ("…" if start else "") + body[start : end - 1].strip() + "…"
    return prefix + "…" + body[start:end].strip()
