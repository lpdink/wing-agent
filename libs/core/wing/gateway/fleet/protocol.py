"""Fleet hosts API wire models."""

from typing import Literal

from pydantic import BaseModel, FiniteFloat

HostStatus = Literal["unknown", "connecting", "online", "offline"]


class FleetHealth(BaseModel):
    version: str
    commit: str | None
    uptime: FiniteFloat


class FleetHost(BaseModel):
    alias: str
    hostname: str | None = None
    user: str | None = None
    status: HostStatus
    health: FleetHealth | None = None
    last_probe: float | None = None
    error: str | None = None


class FleetHostsResponse(BaseModel):
    hosts: list[FleetHost]
