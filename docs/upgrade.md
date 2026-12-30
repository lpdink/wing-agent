# Upgrading Wing from 0.10.0 to 0.11.0

Wing keeps your YAML, file sessions and SQLite data in place. The new Go gateway
can continue existing sessions and read archived history and memories. A first
open may rebuild the memory search index. Provider cache hits may drop briefly
(roughly a five-minute cache window). Finish active work first. In-flight turns
and unanswered prompts cannot be carried across a process restart.

## Stop and back up

1. Check `wing status` and the configured host and port. Keep the same
   `WING_HOME` (default `~/.wing`) and `WING_SESSIONS_PATH` throughout. Pause
   automation, wait for active turns, and close clients that might restart the
   service. Run `wing stop` with the old installation.
2. Wait for the old process to exit and release its locks. An unreachable port
   alone is insufficient. Keep a single writer even if two processes would use
   different ports. Never remove a lock file to force a handoff.
3. Make and verify a private cold copy of the entire Wing home **and** any
   external session directory or symlink targets. Preserve permissions, hidden
   files, and links. Include `core/config.yaml`, `core/wing.db`, `core/memory/`,
   and any SQLite `-wal`, `-shm` or `-journal` files with their databases. The
   session root (default `core/sessions` under Wing home) includes metadata,
   JSONL history, attachments, media, and `.archive` with its index and gzip logs.
   Keep the snapshot offline. It may contain keys and private conversations.

## Install and check both commands

There is no built-in updater. Once the 0.11.0 wheels are available, activate
the environment that installed 0.10.0 and use **one** of these commands.
Both were tested for fresh installs and in-place package upgrades on Linux x86-64.

```sh
python -m pip install --upgrade wing-agent==0.11.0
# Alternative for uv-managed environments
uv pip install --upgrade wing-agent==0.11.0
```

The [uv tool command](../README.md#quick-start) installs the two executable
packages directly in a separate environment. Check for conflicting older tools
before switching install methods. Installing a package does not stop the running
gateway or copy a replacement to `$WING_HOME/bin`.

`wing start` and commands that auto-start Wing **reuse a healthy gateway first**,
even if you installed a new version or changed `WING_GATEWAY_CMD`. When Wing
needs to launch a new process, including during `wing restart`, it checks
these locations in order.

1. `WING_GATEWAY_CMD` if set. Give one executable path without arguments. An
   empty or invalid value stops the launch without trying the next location.
2. `$WING_HOME/bin/wing-gateway`
3. The first executable `wing-gateway` on `PATH`.

Before starting Wing, check for a stale override or a copy in `$WING_HOME/bin`.
An older environment on `PATH` can still supply either command. Activate the
upgraded environment and check both commands in the shell you will use to
start Wing. `command -v wing-gateway` checks only the shell's lookup. To select
a specific gateway, set `WING_GATEWAY_CMD` to its absolute path in that shell.

```sh
command -v wing
command -v wing-gateway
wing --version
wing start
wing status
wing ps --all --json
wing archive --list --json
wing memory list --json
```

Compare the client version and commit with the **running service** in `wing status`.
Check a known session and its history before resuming automation. On failure,
stop all writers and preserve the failed state separately. **In-place downgrade
is not guaranteed.** To go back, restore the entire pre-upgrade snapshot to its
original paths with the matching old software. Later writes stay in the newer
copy. Wing does not merge them into the restored data.

## Session tools and backups

New sessions record the template's initial tool selection or your explicit
`tools` override. Editing or deleting the template later leaves that recorded
selection in place. Use `wing update` to change an existing session. A session
keeps its selected references when a host goes offline. Once a conversation
starts, the model's tool declarations stay frozen across eviction and restart
until compaction commits. Built-in tools always validate arguments and run
using the installed gateway. If an upgrade changes a parameter or default,
the next successful compaction publishes the current built-in declarations.
Remote tools still require the selected model name and input contract.

Back up and restore **the complete session directory** with the gateway stopped.
`metadata.json` can point to a tool snapshot in `tool-window-a.json` or
`tool-window-b.json`. Keep both files when present, together with the matching
history and hidden files. The active slot is identified by metadata and a
checksum. Copying individual files or mixing backups can prevent recovery.
The same rule applies to archived sessions.

## If a session appears in the list but will not resume

The list can show a session using its history alone. If an existing
`metadata.json` is unreadable, corrupt or a symlink (even a dangling one), the
gateway refuses to load that session for execution. Resume, send, archive or
restore can return `500 internal_error` naming `metadata.json`.

**Do not delete the file or replace it with `{}`.** Older sessions that genuinely
lack metadata can inherit current defaults, including YOLO and tool access.
Stop writers and [back up](#stop-and-back-up) the session directory, including
any link and its target. Check permissions on metadata and the tool snapshot.
A missing, unreadable or damaged referenced snapshot also blocks resume.
Repair a copy or restore the complete session directory from one known-good
backup. Preserve the original separately. Retry the operation and verify the
session's tools, YOLO setting and history before sending new work.

## Numbers in session output

If the Rust client cannot preserve a tool argument's numeric value, it displays
the original token in a string such as `[number: 1e400]`. This can also appear in
CLI JSON and stdio output. The display conversion leaves stored history, gateway
responses and execution inputs unchanged. Never feed these strings back as tool
arguments.

For counts outside the signed 64-bit range, the client clamps session totals and
cache summary counts to the nearest limit. It treats an out-of-range token count
for an individual model call as zero.

## When settings cannot be edited safely

The Rust client checks the whole settings document before using it. A number it
cannot preserve exactly (for example, a very small decimal in `extra_body`) or
a reserved JSON key can block **`wing config get` and `wing config list`** as well
as writes, the TUI `/settings` panel and the setup wizard. Even unrelated settings
can be unavailable. `--force` only bypasses the concurrent edit check.

A running gateway with a valid configuration continues serving requests. Use
`wing config path` to locate the local YAML and `wing config doctor` to check its
status. Edit `$WING_HOME/core/config.yaml` directly, preserving the intended values.
Run `wing reload` and check its report. Restart for settings that require it.
If the gateway is already in setup mode, fix the YAML and restart the gateway
instead of relying on reload.

## Permissions and extensions

Wing no longer registers the separate image reader or the task-list tool.
Use `wing tools` to check the available names and remove retired entries from
your tool lists. Keep `Read` once if the agent may read both text and images.
For image-only access, leave out `Read` and attach selected images as user
input. Wing preserves your YAML and past tool calls.

- In `agents[].tools`, list only the tools the template may use. Unknown
  names are skipped. Omitting the key and setting `tools: []` both grant
  zero tools.
- On a new session, omitting `agent.tools` inherits the template's tools.
  To grant no tools, send `{"agent":{"tools":[]}}` in the create request.
  Explicit overrides containing an unknown name fail with HTTP 400.
- For a new stdio session, select the empty template by name, for example
  `wing -p "Summarize this" --agent restricted`. Omitting `--tools`, passing
  `--tools ""` and passing `--tools default` all inherit the template's tools.
  Check the template first because new stdio sessions enable YOLO.
- For an existing session, use `wing update SESSION_ID --tools-add Read --tools-remove Bash`
  to change individual selections or `wing update SESSION_ID --tools ""` to
  clear all tools. Verify `tool_refs` with `wing info SESSION_ID`. See
  [Selecting tools for a session](../README.md#selecting-tools-for-a-session).

### Other permission and extension changes

- The top-level `yolo` defaults to `false`. An agent's `yolo` can override it
  (`null` inherits). Without YOLO, each nonempty built-in Bash call, even
  whitespace or a repeated command, requires approval. Rejection, cancellation
  or no answer leaves it unexecuted. Approval covers the entire command string.
- New `wing run` and stdio (`wing -p`) sessions force YOLO. Restrict tools before
  dispatch. `wing run -r` keeps the session's YOLO setting. `wing resume` loads
  an existing session without sending a new prompt.
- A session without an explicit tool list inherits its template. On resume,
  an explicit list keeps its saved references, including offline tools. Calls
  to those tools remain unavailable until their hosts return. Check `tools`
  in `wing info <id>` for currently resolvable names. When restoring references
  without a tool snapshot, a model name collision disables all tools. The
  subscription warning identifies the conflicting references. Use
  `wing update SESSION_ID --tools-remove HOST.TOOL` to remove one of them,
  or replace the list with `wing update SESSION_ID --tools Read,Glob`.
  Check `tool_refs` before continuing.
- The old YAML keys `safe_command_patterns` and `hooks` survive unrelated saves
  as extra fields. Neither key is an active setting. Replace allowlists with
  individual approvals or knowingly enable YOLO in a trusted environment.
- Wing no longer imports Python hooks. Move session setup, input filtering and
  tool checks into your own scripts or [SDK client](../libs/wing-sdk/README.md).
  Re-establish any redaction or access checks **before** resuming work. Remote
  tools must enforce their own policy.
- The three distributions no longer provide `import wing_agent` or the `wing`
  Python runtime API. The separate `wing-hooks` package is retired. Use HTTP,
  WebSocket or the SDK. For a pip or uv pip install, query `importlib.metadata.version("wing-agent")`
  in the installation environment. `wing --version` also works for tool installs.
