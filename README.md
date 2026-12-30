<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg">
    <img src="assets/banner-dark.svg" alt="wing — pixel seagull mascot and command-line wordmark" width="620">
  </picture>
</p>

# wing-agent

<p align="center">
  <strong>Towards general agent runtime.</strong>
</p>

<p align="center">
  <a href="https://pypi.org/project/wing-agent/"><img src="https://img.shields.io/pypi/v/wing-agent" alt="PyPI"></a>
  <a href="https://github.com/lpdink/wing-agent/blob/develop/LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="License"></a>
</p>

> **⚠️ Experimental** — Expect breaking changes until v1.0.

Wing pairs a Rust terminal client (`wing`) with a native Go service (`wing-gateway`).
Both run without a Python interpreter. [Install Wing](#quick-start) or
[upgrade from 0.10.0](docs/upgrade.md).

## Why wing?

**Your context is yours.** No hidden system prompts, no scaffolding injected behind your back. What the model sees is what you wrote — your prompt, your tools, your history. When a run goes sideways, you can read exactly what happened.

**Cache-first by construction.** We never rewrite the prefix a provider can cache: apart from compaction, the conversation only grows. Long sessions stay fast and cheap instead of being re-processed from scratch every turn.

**Lean tool schemas.** The built-in tools use the smallest schemas that still do the job — under 2K tokens of tool overhead in your window, not 10K. Fewer tokens spent describing tools is more room for your code.

## Built for machine speed

The TUI never re-renders the whole answer: markdown blocks are promoted once when they
close, and every frame re-renders only the live tail. A frame costs what is *on screen*,
not what the answer has grown to.

Same text, same terminal, four feed rates — scripted feeds, real rendering:

**30 tok/s** — a top-tier reasoning model.
<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-30.gif" alt="wing streaming at 30 tokens per second" width="900"></p>

**60 tok/s** — a current flagship.
<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-60.gif" alt="wing streaming at 60 tokens per second" width="900"></p>

**240 tok/s** — a fast "flash" tier.
<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-240.gif" alt="wing streaming at 240 tokens per second" width="900"></p>

**3,000 tok/s** — about 10× the fastest models shipping today. The UI does not care.
<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-3000.gif" alt="wing streaming at 3000 tokens per second" width="900"></p>

End-to-end display latency — provider → gateway → WebSocket → TUI → terminal, one token
per frame (historical M6 Mac mini measurements, predating the Go gateway):

| Feed rate | p50 | p99 |
|---|---|---|
| 3,000 tok/s | 17 ms | 28 ms |
| 30,000 tok/s | 13 ms | 22 ms |
| 45,000 tok/s | 10 ms | 30 ms |

For a fresh measurement, see [local benchmarks (中文)](gateway/README.md#本地测量).

## Quick Start

Upgrading from 0.10.0? **[Stop the gateway and make a cold backup first](docs/upgrade.md).**
The 0.11.0 wheel targets are Linux x86-64 (glibc 2.28+) and macOS arm64.
The cross-built macOS pair requires macOS 13 or later. Check both release
wheel tags for the final minimum. Use an activated Python 3.12+ environment
for installation and choose one installer once the wheels are available.

```sh
python -m pip install wing-agent==0.11.0
# Or use uv in the same kind of environment
uv pip install wing-agent==0.11.0
```

`wing-agent` contains only metadata and pins `wing-cli` and `wing-gateway` to the
same version. Both commands are installed. There is no `wing_agent` module or
built-in updater. On Linux with uv 0.13.13, `uv tool install wing-agent` exited
with code 2 because the package itself exposes no executable. To put both
commands on the uv tool path, install them together.

```sh
uv tool install wing-cli==0.11.0 --with-executables-from wing-gateway==0.11.0
```

Review [Fleet](#fleet-gateways) before starting Wing on a machine with SSH aliases.
Run `wing` to open setup and enter your provider, key and model. To configure it
manually, edit `$WING_HOME/core/config.yaml` (`WING_HOME` defaults to `~/.wing`).
Replace the example credentials and model name with your own.

```yaml
providers:
  - name: default
    protocol: openai
    base_url: "https://your-api-endpoint/v1"
    api_key: "sk-xxx"
    models:
      - id: main
        name: gpt-4o
        capabilities: {vision: true}

agents:
  - name: default
    model: main
    default: true
    tools: [Bash, Read, Write, Edit, Glob, Grep, AskUserQuestion]
```

## Configuration

The agent references a declared model ID (defaults to the model name). Use
`/reload` in the TUI after editing the gateway YAML. Check the result for
settings that apply to new sessions or need `wing restart`. TUI preferences
live in `$WING_HOME/tui/config.yaml`. For the `anthropic` protocol, set the
provider's `max_tokens` and use its Messages API base URL.

### Bash approvals

By default the built-in `Bash` asks before **every nonempty command**. Approve
once or reject. Choosing `yolo` runs it and skips future checks in that session.
Use YOLO only with trusted inputs and tools. **New `wing run` and `wing -p`
sessions enable YOLO automatically.** `wing run -r` keeps the existing setting.
See the [migration notes](docs/upgrade.md#permissions-and-extensions) before
relying on automation.

### Memory

Wing shares memories across sessions and workspaces in one data directory. Explicit
and Dream notes can be edited or deleted. Trace entries are a read-only projection
of committed file-session history, including archived sessions and records from
before a rewind or context compaction. Deleting a note leaves its source history
and backups intact. Any client that can reach a gateway with authentication disabled
can read memories and edit or delete notes.

```sh
wing memory create --summary 'Archive recovery' --content 'Read the plain log first.'
wing memory list --workspace "$PWD" --source dream --source explicit --limit 10
wing memory search --source trace -- 'history.jsonl.gz'
wing memory get 1842 --json
wing memory update 1842 --content - < correction.md
wing memory delete 418
```

Use an ID from your results. All six commands support `--json`. `create` and
`update` accept `--content -` to read UTF-8 from stdin. An update replaces the
supplied fields and preserves the original source. If a write times out or its
result is uncertain, check by ID or search before retrying.

Lists and searches return summaries. Filter by source, session, exact recorded
workspace, model, message UUID, or a zoned time range (`since` inclusive, `until`
exclusive). Limits are integers from 1 to 100 and default to 5. The offset defaults
to 0. Pass `next_offset` with the same filters to read the next page. Concurrent
changes can shift results between pages.

The matching HTTP routes are `POST /api/memory`, `POST /api/memory/list`,
`POST /api/memory/search`, and `GET`, `PATCH`, or `DELETE` on `/api/memory/{id}`.
List accepts `{}` for defaults and search requires `text`. Use JSON request bodies
for create, list, search, and update. All entry points use the same integer IDs.

Both background features are off by default. Set `memory.dream_idle_seconds` to a
positive number (for example, `270`) for idle Dream processing, or set
`memory.index_history: true` to collect file-session history. Restart the Gateway
after changing either setting. Disabling Dream preserves existing notes. Turning
collection off preserves queries against the indexed snapshot. An ID from a paused
history source returns 404. Use a trace list or search to see warnings and recovery
guidance. Re-enabling collection resumes from saved progress.

The database is `$WING_HOME/core/memory/memory.db` (default `~/.wing/core/memory/memory.db`).
If the Gateway reports `memory_schema_error`, stop it, back up the entire `core/memory`
directory, and move the old database and its sidecars out of that directory before
starting the new version. Extract old notes from the backup as needed. History
collection can rebuild traces from available logs and will assign new IDs. For a
permanently replaced or removed history source, use the offline procedure that
resets its trace projection and cursor by history root and session ID.

With `gateway.metrics.enabled`, `/metrics` exposes per-source summary hits and
successful detail reads, Aside generation, Dream batch and note outcomes, and
context compaction generation, output format, and application. The counters reset
on process restart. A successful Aside can yield no saved notes, and a generated
compaction may still be pending. Format compliance measures the response structure.
See the detailed reference and local benchmark instructions in the [memory guide (中文)](docs/memory.md).

### Fleet gateways

At startup, Fleet discovers explicit aliases in `~/.ssh/config` and its included
files. Fleet is enabled by default and attempts a BatchMode SSH connection to
every discovered alias selected by `fleet.include`. An empty include list
selects all discovered aliases. OpenSSH can execute `ProxyCommand` and
`Match exec` from the user's SSH configuration during these attempts. Use
`fleet.exclude` to skip aliases, or set `fleet.enabled: false` to disable Fleet
SSH discovery and close existing tunnels. The alias `local` is reserved for
the hub itself. An SSH `Host local` entry is skipped.

When a health probe confirms that an SSH alias points back to the running
hub, both `/api/fleet/hosts` and `/api/fleet/refresh` list that gateway once
as `local`. The alias still works at `/m/<alias>/`. Offline aliases and
aliases for other gateway instances remain visible.

The hub serves its local gateway at the usual origin and automatically proxies
remote HTTP endpoints at `/m/<alias>/`. WebSocket proxying covers `/ws` and
`/ws/term`. New remote WebSocket endpoints require registration in the hub.
Keep each remote gateway bound to loopback. Use only trusted SSH aliases
for Fleet. The hub forwards request headers and query strings to the
selected gateway. When a remote gateway uses its own key, set
`fleet.hosts.<alias>.api_key` to send it as the upstream bearer credential.
`fleet.hosts.<alias>.port` overrides the default remote gateway port of `32523`.

## Built-in Tools

Install ripgrep (`rg`) on the gateway host for `Glob` and `Grep`.

| Tool | Description |
|------|-------------|
| `Bash` | Run shell commands under the session’s approval policy |
| `Read` | Read lines of text or attach a local image to a vision model |
| `Write` | Create or overwrite files |
| `Edit` | Surgical string replacement in files |
| `Glob` | Find files by pattern |
| `Grep` | Search file contents with regex |
| `AskUserQuestion` | Ask the user a question |

`Read` detects PNG, JPEG, GIF and WebP by their headers, even without a file
extension. Relative paths start in the session workspace. For example, these
calls read the last 20 lines of a log and attach a screenshot.

```python
Read(path="build.log", offset=-20, limit=20, line_numbers=True)
Read(path="artifacts/screenshot.png")
```

Line options apply only to text. Images require `capabilities: {vision: true}`
on the model. The gateway checks `images.max_bytes` (default 4.5 MiB) and
`images.max_edge` (default 8000 pixels) before storing an image in the session.
The result includes a short summary and a media reference. See the
[upgrade guide](docs/upgrade.md#permissions-and-extensions) for existing tool lists.

Memory tools are opt-in in an agent's `tools` list. `MemoryQuery` lists summaries,
searches with `text`, or opens a detail with `id` alone. `MemoryWrite` creates,
updates, and deletes notes.

```python
MemoryQuery(text="archive recovery", sources=["explicit", "dream"])
MemoryQuery(id=1842)
MemoryWrite(action="create", summary="Archive recovery", content="Read the plain log first.")
MemoryWrite(action="update", id=1842, content="Read gzip when the plain log is missing.")
MemoryWrite(action="delete", id=418)
```

Host custom tools in a separate process with the [Python SDK (中文)](libs/wing-sdk/README.md). Remote tools enforce their own permissions.

## Selecting tools for a session

Use `wing tools --json` to find the `ref` of an online tool. A remote tool's
ref includes its host, for example `browser.capture`. Use `wing info` to
check the session's `tool_refs`, including selections whose hosts are offline.
The `tools` field lists the model names that currently resolve.

```sh
wing tools --json
wing update "$SID" --tools-add Read,browser.capture --tools-remove Grep --json
wing update "$SID" --tools-add Edit --tools-add Write
wing update "$SID" --tools-remove browser.capture
wing info "$SID" --json
```

Repeat either flag or separate refs with commas. Wing trims spaces around each
ref and rejects empty entries. The gateway applies both lists in one update,
removing first and adding second. If a ref appears in both lists, it stays
selected. `Read` and `default.Read` refer to the same built-in tool. The JSON
receipt's `applied` list shows the fields and values submitted.

Other selections survive the update, including offline tools. You can remove
an offline tool at any time. Adding a new tool requires an available declaration.
If any addition fails, the entire update fails. Changes take effect for new calls
immediately. During a conversation, the model receives a reminder when the
selection changes. Its tool declarations refresh after successful compaction.

Use `wing update "$SID" --tools Read,Edit` to replace the whole selection or
`wing update "$SID" --tools ''` to clear it. Keep `--tools` and `--agent`
separate from `--tools-add` and `--tools-remove`. Use these two flags only with
`wing update`.

## Terminal rendering

A terminal UI that renders what the model actually produces, not a log of it: streaming
markdown with syntax highlighting, LaTeX (`$…$`, `$$…$$`, AMS environments) composed into
the character grid, and local images drawn inline where the terminal speaks a graphics
protocol (kitty / iTerm2) or clickable where it doesn't. The same goes the other way:
`Read` hands a screenshot or chart to a vision model without ever putting image bytes
in the transcript.

An `Edit` shows a syntax-highlighted diff against the real file. A `Bash` call
shows the command and its output. The [local demo](scripts/demo/serve.py) uses
both to fix a failing test suite and verify the change.

## Magic Commands

Type `/` in the TUI to see available commands.

Use `/rewind` to edit and resend a message or `/fork` to start a separate
session. Both pick from the active context window. After compaction the
summary is the earliest choice. Selecting it returns the summary as a draft
with no earlier conversation in context. Earlier records remain in the source
history. After a rewind, messages on the discarded branch also become
unavailable as targets.

Run `wing branches <session-id>` to refresh the list of UUIDs before using
`wing fork --at` or `wing rewind --to`. The `current` option copies the full
history when forking and leaves the session unchanged when rewinding.

## Headless mode (stdio)

`wing` also runs headless with a Claude Code compatible stdio protocol — alias `wing` as `claude` to plug into external orchestrators, or drive it from scripts:

```bash
wing -p "list the files in this directory"                    # text (default): final result only
wing -p "list files" --output-format json                     # single result JSON object
wing -p "list files" --output-format stream-json              # real-time NDJSON stream
```

Useful flags: `-m/--model`, `-r/--resume`, `--system-prompt`, `--append-system-prompt`, `--max-turns`, `--effort`, `--input-format`. Unknown `--xxx` flags are ignored for Claude compatibility.

## Editor integration (ACP)

`wing acp` serves stable Agent Client Protocol v1 and draft v2 over stdio. In T3 Code, use the local command `wing` with `acp` as the first argument. Starting `wing acp` trusts the MCP servers supplied by that client; client-supplied stdio programs run with the current OS user's permissions, and MCP calls need no Wing secondary confirmation. See [T3 setup, supported options and limitations](docs/acp.md) and [MCP setup](docs/acp-mcp.md).

## Developing

From a checkout, `make build` builds both native binaries and `make run` starts
the client. See [AGENTS.md](AGENTS.md) and the [gateway guide](gateway/README.md)
for prerequisites, testing and release checks (中文).

## License

[Apache-2.0](https://github.com/lpdink/wing-agent/blob/develop/LICENSE)
