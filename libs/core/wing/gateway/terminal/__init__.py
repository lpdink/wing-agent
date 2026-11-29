"""In-memory PTY terminals exposed by the gateway."""

from .routes import router as terminal_router

__all__ = ["terminal_router"]
