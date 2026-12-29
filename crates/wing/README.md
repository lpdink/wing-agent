# wing-cli

The `wing` binary for [wing-agent](https://github.com/lpdink/wing-agent) — one Rust executable providing four frontends:

- **TUI** (default): interactive, human-in-the-loop session
- **stdio** (`wing -p`): headless, Claude Code compatible NDJSON, so external orchestrators can drive wing
- **ACP** (`wing acp`): a stdio server for stable v1 and draft v2. See the [T3 and ACP guide](https://github.com/lpdink/wing-agent/blob/develop/docs/acp.md)
- **Orchestration CLI**: background tasks (`wing run` / `wait` / `ps` / `info` / `tail` / `head`) and gateway lifecycle (`wing start` / `stop` / `restart` / `status`)

Install the same version of the Rust client and the native Go gateway with
`python -m pip install wing-agent==0.11.0` in a Python 3.12+ environment once
the 0.11.0 wheels are available. The two commands
run without Python. `wing-agent` is a metadata package, so for uv tool installs
use `uv tool install wing-cli==0.11.0 --with-executables-from wing-gateway==0.11.0`
when installing 0.11.0.

New `wing run` and `wing -p` sessions skip Bash approvals (YOLO). Resuming with
`wing run -r` preserves the session's policy. `wing start` can reuse an older
running gateway. Before updating, follow the [upgrade guide](https://github.com/lpdink/wing-agent/blob/develop/docs/upgrade.md).

See the [project README](https://github.com/lpdink/wing-agent/blob/develop/README.md).
Licensed under Apache-2.0.
