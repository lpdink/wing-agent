"""Periodic discovery and indexing of committed file history."""

from wing.background.job import PeriodicJob
from wing.memory.trace import TraceIndexer


def trace_job(trace: TraceIndexer) -> PeriodicJob:
    return PeriodicJob("memory-trace", 5.0, trace.tick, initial_delay_seconds=0)
