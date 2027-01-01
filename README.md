<p align="center">
  <a href="https://lpdink.github.io/wing-agent/">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
      <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg">
      <img src="assets/banner-light.svg" alt="Wing — One shell. Many agents. Visit the Wing website." width="100%">
    </picture>
  </a>
</p>

<a name="wing-agent"></a>
<h1 align="center">One shell. Many&nbsp;agents.</h1>

<p align="center">
  Run an AI team from your shell.<br>
  Close the terminal. Work continues.<br>
  Rejoin the same session in your <a href="#editor-integration-acp">editor</a>.
</p>

<p align="center">
  <a href="#quick-start"><strong>Quick&nbsp;Start</strong></a> ·
  <a href="#the-last-seat">Run&nbsp;two&nbsp;agents</a> ·
  <a href="https://lpdink.github.io/wing-agent/replay/">Replay&nbsp;the&nbsp;handoff</a> ·
  <a href="https://github.com/lpdink/wing-agent">★&nbsp;Star</a> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="https://lpdink.github.io/wing-agent/replay/"><img src="assets/one-sky.gif" alt="Two clients share a Wing session. Both disconnect before Wing edits sky.json. Both reconnect to the same diff." width="100%"></a>
</p>

**Close both clients. The edit still lands.** A asks how many gulls are in
`sky.json`. B says “Add one.” With both clients offline, Wing changes `"gulls":0`
to `"gulls":1`. When they reconnect, both see the same eight messages and the same diff.

[Replay the events](https://lpdink.github.io/wing-agent/replay/) · Real gateway,
scripted provider, two local WebSocket clients. Illustrated views.

## Quick Start

Wing is [open source](LICENSE) and experimental. Expect breaking changes before 1.0.

**Already use Wing?** Finish active work, stop the old gateway, verify lock release
and [make a cold backup](docs/upgrade.md#stop-and-back-up) before replacing either
command. Follow [Changing an installation](docs/install.md#changing-an-installation)
to upgrade both together.

**Fresh install** · Linux x86-64 (glibc 2.28+) or Apple silicon (macOS 13+, native arm64 shell).
You'll need `curl`, `unzip` and Perl 5. No Python or sudo required.
[Requirements](docs/install.md#requirements) · [Inspect the installer](site/install.sh) · [Build from source](#developing)

The installer verifies both downloads from the [latest stable release](https://github.com/lpdink/wing-agent/releases/latest)
against GitHub’s SHA-256 hashes. The default directory is `~/.wing`. For a custom
location, export an absolute `WING_HOME` **before installing** and keep it set
in every terminal.

```sh
curl -fsSL https://lpdink.github.io/wing-agent/install.sh | sh
```

The wizard turns Fleet and YOLO off in its new template. In existing or manual
configurations, **[Fleet](#fleet-gateways) defaults to trying SSH aliases** if
`fleet.enabled` is omitted.

**In the same terminal**, run the installer’s `export PATH` line before starting
Wing in a trusted directory. The gateway inherits this `PATH` so agents can run
`wing` from Bash. For the default installation, run both lines together.

```sh
export PATH="$HOME/.wing/bin:$PATH"
~/.wing/bin/wing
```

For a custom install, use `export PATH="$WING_HOME/bin:$PATH"` followed by
`"$WING_HOME/bin/wing"`.

The wizard labels are in Chinese.

1. Under **选择服务**, use ↑ / ↓ to choose **OpenAI**, **Anthropic** or **DeepSeek** and press Enter.
2. Press Enter to accept the official **Base URL** or paste a trusted compatible base URL and press Enter.
3. Paste your **API key** and press Enter. Wing masks it on screen and saves it in `core/config.yaml` under your Wing home.
4. Under **模型名**, enter the API name of a tool-capable model available to your account, such as [`deepseek-flash`](https://api-docs.deepseek.com/api/create-chat-completion/) for DeepSeek. Press Enter to save.

| Provider | Official base URL | Wing appends |
| --- | --- | --- |
| OpenAI | `https://api.openai.com/v1` | `/chat/completions` |
| Anthropic | `https://api.anthropic.com` | `/v1/messages` |
| DeepSeek | `https://api.deepseek.com` | `/chat/completions` |

Setup saves locally. Send `Reply with one word for flight.` to check
that the key and model work. Your provider may receive file contents and charge
for usage. Keep the gateway on loopback. Authentication is off by default.
See [OpenAI and DeepSeek options](#openai-and-deepseek-options) before using `/think`.

In each new terminal, repeat the installer’s `export PATH` line or add it to your
shell profile. Check the running gateway with `wing status` and the configured
models with `wing models`.

<details>
<summary>Alternative fresh installs with pip or uv, including uv tool</summary>

Choose one installer. In an activated Python 3.12+ environment, run
`python -m pip install wing-agent` or `uv pip install wing-agent`.
[wing-agent on PyPI](https://pypi.org/project/wing-agent/) is a metapackage that
pins `wing-cli` and `wing-gateway` to the same version. It has no executable,
`wing_agent` module or built-in updater.

For `uv tool`, install both executable packages directly. Replace `X.Y.Z` with
a version published for both packages.

```sh
uv tool install wing-cli==X.Y.Z --with-executables-from wing-gateway==X.Y.Z
```

Check both paths with `command -v wing wing-gateway`, then run `wing --version`
and check [Fleet](#fleet-gateways) before starting `wing`.

</details>

## The last seat

A flight has one seat left. **Can you sell it?** Give the policy to one agent
and the booking function to another. Open a second terminal with `wing` on `PATH`.

**New `wing run` and `wing -p` sessions skip Bash approvals (YOLO).** This
example gives each agent only `Read`. It can still read outside the temporary
directory. Use an account with access only to files you can share with your provider.

```sh
(
  demo=$(mktemp -d) && cd "$demo" || exit 1
  printf 'Demo directory: %s\n' "$PWD"
  printf '%s\n' 'Sell a ticket if at least one seat is left.' > policy.md
  printf '%s\n' 'def can_sell(left):' '    return left > 1' > booking.py

  wing run --tag last-seat --title policy --tools Read \
    -p 'Read policy.md. One seat left. Can we sell it? Quote the rule.'
  wing run --tag last-seat --title code --tools Read \
    -p 'Read booking.py. What does can_sell(1) return? Quote the line.'
  wing ps --tag last-seat
)
```

Each `wing run` returns a `session_id` as soon as the job is dispatched. The
second agent can start while the first is reading. **Got both IDs? Close that
terminal.** Leave the host and background gateway running. Restarting the gateway
interrupts active turns.

In a fresh window, find both jobs again, even if they've finished.

```sh
wing ps --tag last-seat
```

Use the full IDs from this run. In the terminal UI you left open, type
`/session <id>` with the `code` ID. Join mid-turn and you'll get the current
state followed by live updates. Back in the shell, check the rule with
`wing tail POLICY_ID --filter content` once the `policy` agent finishes.

When both finish, ask the `code` agent this in the terminal UI. The function
is already in the conversation.

> Policy says we can sell the last seat. Give me one failing assertion for the function you just read.

<details>
<summary>What happened to the last seat?</summary>

The policy allows the sale. The function returns `False` because `1 > 1` is
false. The assertion `assert can_sell(1) is True` catches the bug. Neither
agent can edit the file or execute the test with the selected tool. When done,
remove the two files and the printed demo directory. Wing stores history separately.

</details>

## Why Wing?

**Your AI team has a `ps` command.** A tag groups independent sessions.
An agent with Bash can also use `wing run` to delegate work. `wing ps --tree`
shows the parent and children. By default a child requests a notification to
its parent when it asks a question or settles. Check `notify` on the receipt.

If the gateway started before you set `PATH`, changing it in another terminal
won’t update the running gateway. In the agent’s Bash commands, use
`~/.wing/bin/wing run` or the full path to your custom installation.

| In a shell, replace the uppercase IDs | What you get |
| --- | --- |
| `wing wait POLICY_ID CODE_ID` | Wait for both sessions. Check each result for questions, errors or timeouts. |
| `wing tail CODE_ID --filter content` | Read recorded assistant replies. |
| `wing asks CODE_ID` | Find a pending question and its tool call ID. |
| `wing run -r CODE_ID -p 'Suggest a fix.'` | Continue the conversation with the same tools and YOLO setting. |
| `wing cache CODE_ID` | Inspect where the model request stopped sharing a cacheable prefix. |

For scripts, add `--json` to a `wing run` command and read `.session_id` from
the receipt. `wing info CODE_ID --json` shows the model, tools and session state.
You can [select tools per session](#selecting-tools-for-a-session) and
[connect an editor](#editor-integration-acp) to the same gateway.

**Wing helps build Wing.** Its author remembers using it on this codebase as
soon as the first tool loop worked. Even the [commit hook](.githooks/commit-msg) can
ask `wing info` which model to credit. [The fix for that lookup](https://github.com/lpdink/wing-agent/commit/bb9343cec76b7349ed9f81f57f7e697a80e52dc6)
has a model co-author credit of its own.

In one private research run, **20 agents on two machines** worked through
**3,348 historical logs in about 32 minutes**. Timing is specific to that job.

## Configuration

The Rust client (`wing`) connects to a Go service (`wing-gateway`) that owns
the sessions, runs built-in tools and calls your model. Keep the client and
gateway versions matched.

For manual setup, edit `$WING_HOME/core/config.yaml`. Replace the example URL,
key and model name, and only enable vision if your model supports it.

```yaml
fleet:
  enabled: false
yolo: false
providers:
  - name: default
    protocol: openai
    base_url: "https://your-api-endpoint/v1"
    api_key: "sk-xxx"
    explicit_cache_mode: false
    models:
      - id: main
        name: your-model-name
        capabilities: {vision: true}

agents:
  - name: default
    model: main
    default: true
    tools: [Bash, Read, Write, Edit, Glob, Grep, WebFetch, AskUserQuestion]
```

The agent references a declared model ID (defaults to the model name). Use
`/reload` in the TUI after editing the gateway YAML. Check the result for
settings that apply to new sessions or need `wing restart`. TUI preferences
live in `$WING_HOME/tui/config.yaml`. For the `anthropic` protocol, set the
provider's `max_tokens` and use its Messages API base URL.

### OpenAI and DeepSeek options

With `protocol: openai`, Wing never adds `enable_thinking`, `preserve_thinking`
or `cache_control` automatically on `api.openai.com` or `api.deepseek.com`.
Wing passes through extensions you set in `extra_body`. The service may reject
unsupported fields. `/think` shows your session preference, which can differ
from the model’s actual behavior.

- **OpenAI** has no universal on/off switch in Chat Completions. `/think on`
  and `/think off` only update the session preference. `/think high` sends
  `reasoning_effort: high`. Supported values depend on the model. Switching
  to `/think off` leaves the effort setting in place.
- **DeepSeek** uses the [native thinking mode](https://api-docs.deepseek.com/guides/thinking_mode).
  Wing maps `/think on` and `/think off` to `thinking.type` values `enabled`
  and `disabled`. `/think high` requests `enabled` with `reasoning_effort: high`.
  DeepSeek gives the mode priority over effort. If you set `extra_body.thinking`,
  Wing keeps your value even when you change the session switch. For example,
  `extra_body: {thinking: {type: disabled}}` keeps thinking off. An explicit
  `null` lets DeepSeek choose the mode based on effort or its own defaults.

With `explicit_cache_mode` enabled, Wing uses the session ID as OpenAI’s
`prompt_cache_key` if the ID exists and you haven’t supplied a key.
It never adds that key automatically for DeepSeek.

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

The first-run wizard writes `fleet.enabled: false` in its new template.
**Omitting the setting enables Fleet.** Check existing or hand-written YAML
before starting the gateway. To stay local, set `enabled: false` under `fleet`
as in the [configuration example](#configuration).

When enabled, Fleet discovers explicit aliases in `~/.ssh/config` and its included
files at startup. It attempts a BatchMode SSH connection to every discovered
alias selected by `fleet.include`. An empty include list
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

With truncation enabled, Bash shares up to 24,000 characters between stdout and stderr.
Short streams release unused space to the other stream. Long streams keep their start and end,
preferably on line boundaries. Exit status, timeout details and spill notices are separate.
Each shortened stream reports its own temporary file (up to 64 MiB) or a storage failure.

`tool_result_truncate.max_length` defaults to 100,000 for general tool results, including `Read`.
Below 24,000 it also lowers the Bash budget and `keep_chars` limits each retained edge.
A null or negative limit disables truncation except for an 8,388,608-character safety limit
per Bash stream.

Install ripgrep (`rg`) on the gateway host for `Glob` and `Grep`.

| Tool | Description |
|------|-------------|
| `Bash` | Run shell commands under the session’s approval policy |
| `Read` | Read lines of text or attach a local image to a vision model |
| `Write` | Create or overwrite files |
| `Edit` | Surgical string replacement in files |
| `Glob` | Find files by pattern |
| `Grep` | Search file contents with regex |
| `WebFetch` | Read a public HTTP(S) document as Markdown |
| `AskUserQuestion` | Ask the user a question |

The setup wizard includes [WebFetch](docs/webfetch.md) for new agents. To add it to an
existing session, use `wing update SESSION_ID --tools-add WebFetch`. Dynamic rendering uses
an isolated instance of Chrome, Chromium or Edge already installed on the gateway host.
If rendering is unavailable, Wing returns readable static content or explains the failure.

`Bash` runs each command in a fresh `/bin/sh -c`. `WING_SESSION_ID` identifies the session.
When available, `WING_MODEL_ID` is the configured model ID, `WING_MODEL_NAME` is the upstream
model name, and `WING_WORKSPACE` is the starting directory for that batch. Use `wing run --help`
to explore multi-agent orchestration.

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

The terminal UI streams Markdown with syntax highlighting and renders LaTeX
(`$…$`, `$$…$$`, AMS environments) in the character grid. Local images appear
inline in terminals that support kitty or iTerm2 graphics and as links elsewhere.
`Read` hands a screenshot or chart to a vision model without ever putting image bytes
in the transcript.

An `Edit` shows a syntax-highlighted diff against the real file. A `Bash` call
shows the command and its output. The [local demo](scripts/demo/serve.py) uses
both to fix a failing test suite and verify the change.

## Built for machine speed

The TUI promotes completed Markdown blocks and re-renders the live tail while
text streams in. See [local benchmarks (中文)](gateway/README.md#本地测量) to measure it yourself.

<details>
<summary>Historical rendering demos and latency measurements</summary>

These scripted feeds show the same text in the same terminal at four rates.

**30 tok/s**

<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-30.gif" alt="wing streaming at 30 tokens per second" width="900"></p>

**60 tok/s**

<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-60.gif" alt="wing streaming at 60 tokens per second" width="900"></p>

**240 tok/s**

<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-240.gif" alt="wing streaming at 240 tokens per second" width="900"></p>

**3,000 tok/s**

<p align="center"><img src="https://github.com/lpdink/wing-agent/releases/download/readme-assets/speed-3000.gif" alt="wing streaming at 3000 tokens per second" width="900"></p>

The following end-to-end display latencies were measured on an M6 Mac mini
before the Go gateway, with one token per frame from provider to terminal.

| Feed rate | p50 | p99 |
|---|---|---|
| 3,000 tok/s | 17 ms | 28 ms |
| 30,000 tok/s | 13 ms | 22 ms |
| 45,000 tok/s | 10 ms | 30 ms |

</details>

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

`wing -p` uses a Claude Code compatible stdio protocol and blocks until the turn
ends. New sessions enable YOLO. Select tools explicitly. An empty `--tools ''`
in this mode keeps the template defaults.

```sh
wing -p 'Read README.md and summarize it.' --tools Read
wing -p 'Read README.md and summarize it.' --tools Read --output-format json
wing -p 'Read README.md and summarize it.' --tools Read --output-format stream-json
```

The default prints the final text. `json` gives one result object and
`stream-json` emits NDJSON. See `wing --help` for `-m/--model`, `-r/--resume`,
`--system-prompt`, `--append-system-prompt`, `--max-turns`, `--effort` and
`--input-format`. Unknown flags may be silently ignored for Claude compatibility.

## Editor integration (ACP)

`wing acp` serves stable Agent Client Protocol v1 and draft v2 over stdio.
**Starting it trusts the client's MCP servers.** Client-supplied stdio programs
can run with your OS permissions. MCP calls need no further Wing confirmation.
See [MCP setup and limits](docs/acp-mcp.md).

Use a trusted client that supports reopening sessions on the same machine,
gateway and workspace path. In T3 Code, set the command to `wing` and its first
argument to `acp`. Choose the existing session in that project. To see history,
the client must request replay via v1 `session/load` or v2 `session/resume`
with replay from the start.

ACP can view a YOLO session. To send a prompt to one you created with `wing run`,
wait for it to go idle and run `wing update SESSION_ID --yolo off` first.
An ACP `session/close` cancels an active local turn. Tools hosted by a client
can become unavailable when it disconnects. See the [T3 setup and protocol guide](docs/acp.md).

## Developing

With Git, Make, stable Rust and the Go toolchain in [go.mod](gateway/go.mod),
run `make build` from a checkout to build both native binaries. `make run`
starts the client. `make install` installs both commands. See [AGENTS.md](AGENTS.md)
and the [gateway guide](gateway/README.md) for prerequisites, testing and
release checks (中文).

## License

[Apache License 2.0](LICENSE)
