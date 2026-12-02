"""Project provider token counts into process-local counters."""

from wing.common.logger import log

from .registry import Counter


def record_provider_tokens(
    counter: Counter, tokens: int, *, kind: str, **labels: str
) -> None:
    if tokens == 0:
        return
    # Binary64 represents every integer through 2**53 exactly.
    if 0 < tokens <= 2**53:
        counter.inc(tokens, kind=kind, **labels)
    else:
        log.warning("Ignoring provider %s token count outside (0, 2**53]", kind)
