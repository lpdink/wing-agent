# Use Wing as an ACP agent

`wing acp` serves Agent Client Protocol over stdin and stdout. A single process can own several Wing sessions. The client launches the process and supplies the workspace for each session. Wing executes built-in tools on the gateway host. Injected MCP tools run through the ACP client or a client-supplied local program. **Starting `wing acp` trusts that client's MCP servers: client-supplied stdio programs run with the current OS user's permissions, and MCP tool calls need no Wing secondary confirmation.** Use a trusted client and a gateway on the same machine, with the same workspace paths.

## Connect T3 Code

1. Install matching `wing` and `wing-gateway` binaries from a build with draft v2 support. From a source checkout use `make install`. Follow the [upgrade guide](upgrade.md) when replacing an existing installation.
2. In the environment running the T3 **server**, open `wing` once to configure a provider and model. Check `wing status`, `wing models`, and `wing acp --help`. The server needs access to that Wing installation, configuration and workspace. If its PATH differs from your terminal, use an absolute executable path. Keep provider credentials in Wing.
3. In the provider settings select **Enter manually → Agent source → Local command**. Name the instance Wing. Enter `wing` as the command and `acp` as the first argument. Put each additional argument on its own line. T3 executes the command directly, so a command path containing `wing acp` would look for one file with that name.
4. Run the provider probe and select a model. Start a thread in a local project, send a text prompt and check that the answer streams. The probe creates a real Wing session and can switch models. To reopen a session, select it from the native sessions for the same project.

The equivalent T3 provider settings fragment is shown below.

```json
{
  "providerInstances": {
    "wing-local": {
      "driver": "acpRegistry",
      "displayName": "Wing",
      "enabled": true,
      "config": {
        "source": "local",
        "commandPath": "wing",
        "commandArgs": ["acp"]
      }
    }
  }
}
```

This configuration works with the local registry and adapter at T3 Code `84a68cf2`. T3 can supply its `t3-code` bridge or other supported `mcpServers` entries without extra flags or a trust file. Open a thread and check an actual tool call. T3 can automatically approve ordinary Bash permission requests; MCP calls need no Wing permission card or answer. See [MCP setup and limits](acp-mcp.md).

## Startup options

Place the options after `acp`. For example, an instance can use `commandArgs` of `["acp", "--agent", "editor", "--model", "local-a", "--effort", "high", "--tools", "Read,Glob,Grep", "--max-turns", "8"]` when those names exist in Wing. These session defaults apply only to `session/new`. Reopening a session preserves its stored configuration. There are no MCP trust options; starting the process trusts the client's supplied MCP servers.

| Option | Behavior |
| --- | --- |
| `--agent NAME` | Select a gateway template. Omission uses the gateway default. |
| `-m ID`, `--model ID` | Initial model ID from `wing models`. |
| `--effort LEVEL` | Initial `low`, `medium`, `high`, `xhigh` or `max` session setting. Only the OpenAI-compatible transport forwards `reasoning_effort`. Model support depends on the provider. |
| `--tools LIST` | Replace the tool set with comma-separated names. An empty string disables tools. Restrict tools at creation if the client should only read files. Supplied MCP tool refs are still selected explicitly when a session activates servers. |
| `--max-turns N` | Positive maximum number of model calls per user turn. |
| `--json` | Global CLI flag. ACP uses JSON-RPC regardless of this flag. |

T3's generic local driver supplies the configured argument array. `wing -p` and top-level `--input-format stream-json` select Wing's separate stdio interface. Keep prompt text, session IDs, resume flags, Claude-specific permission and MCP settings, system prompt overrides and output format flags out of the ACP command. ACP reads one JSON-RPC frame per line. A process waiting for input after manual startup is expected.

## Protocol and capabilities

| Operation | Stable v1 | Draft v2 |
| --- | --- | --- |
| `initialize` | `clientInfo`, `clientCapabilities` → `agentInfo`, `agentCapabilities`, version 1 | Offer version 2 with `info` and `capabilities` → `info`, `capabilities.session`, version 2. T3 sends both generations of fields and detects v2 from `info`. |
| `session/new` | Existing absolute `cwd`, `mcpServers` array | Same, empty MCP list may be omitted. Returns `sessionId` and available configuration. Only a successful activation permits configuration writes. |
| `mcpServers` | Empty or client-supplied stdio entries without `type` (or with `"type":"stdio"`). HTTP/SSE and the ACP carrier are unsupported. | Empty or client-supplied `"type":"stdio"` and `"type":"acp"` entries with arbitrary `serverId`. HTTP and SSE are unsupported. |
| `session/list` | Optional absolute workspace filter and opaque page cursor. Relative filters fail | Same. Pages have at most 100 entries. Keep cursors on the original connection. Refresh on expired cursors. |
| `session/load` | `sessionId`, matching `cwd`, `mcpServers` array. Replays committed messages and tool updates before responding. | Use `session/resume` with `replayFrom: {"type":"start"}`. |
| `session/resume` | `sessionId`, matching `cwd`, optional `mcpServers`. Subscribes without replay. | Same by default. Unknown replay cursors fail. Use the exact session ID returned by `session/list`. |
| `session/prompt` | `sessionId`, `prompt` array. Returns `stopReason` when done or a JSON-RPC error. | After the gateway commits, `messageId` acknowledges the message. The `user_message` echo has the same ID. Both precede permission, elicitation and host-level MCP tool dispatch (which carries no session attribution). Wait for `state_update` with `state: "idle"` for the outcome. |
| `session/update` | Text and thought chunks, `tool_call` and `tool_call_update`, title, commands, configuration and context usage | Message IDs on chunks, `tool_call_update` for creation and changes, diff change lists and patches, plus `running`, `requires_action` and `idle` states for local prompts. |
| `session/cancel` | Notification with `sessionId`. The active prompt ends with `cancelled`. | Same notification. An accepted prompt ends with idle `cancelled`. A cancellation before submission can return a request error without a message ID. |
| `session/close` | Cancels an active local turn, unsubscribes and releases the session without stopping host-owned MCP upstreams. Safe to repeat. | Same. History stays in Wing. |
| `session/set_config_option` | `sessionId`, `configId`, string `value` | Also send `type: "id"`. The response includes the full option list. |

`model` selects a catalog ID. `effort` has category `thought_level`, uses the levels above and accepts an empty string to omit the upstream effort parameter. Both are session settings. The gateway also reports changes made by other frontends. `config_option_update` carries the refreshed options. The model and group keys are `id` and `group` in v1, `configId` and `groupId` in v2.

The client may include `_meta`. Wing assigns it no execution semantics. Nonempty `additionalDirectories`, extra setup fields, unsupported configuration, and unsupported prompt blocks fail the request. Text blocks concatenate in order. A `resource_link` contributes a local file path or an intact URI as text. Wing does not fetch the URI. Image, audio and embedded resource **input** are unadvertised. Unsupported methods such as delete, fork, mode, provider management and authentication return method not found. The agent does not request client filesystem or terminal access.

## Permissions, usage and failures

- Every activation supplies a fresh MCP list, while `wing acp` hosts upstream connections and the published catalog for the lifetime of its connection. Starting `wing acp` trusts that client's MCP servers; there is no trust file, trust flag, allowlist or secondary confirmation. Client-supplied stdio programs run with the current OS user's permissions, and MCP tool calls go directly to `tools/call` without a Wing `session/request_permission` card, including in non-YOLO sessions. The source ACP session incrementally adds its supplied tool refs so its first prompt works even with a restricted template or explicit `--tools` list; it does not overwrite offline selections or resurrect user removals. Other sessions see host tools through `wing tools` and select them with normal tool updates such as `wing update SESSION_ID --tools Read,<host>.<tool>`. Never put credentials in MCP server arguments, tool descriptions, schemas or results: declarations reach the model and actual calls and results appear in session events and history. See [MCP setup and limits](acp-mcp.md).
- New ACP sessions disable YOLO. A restored YOLO session can be viewed, but Wing refuses prompts while YOLO is active. If you own the session and want approval prompts, run `wing update SESSION_ID --yolo off` in Wing. Avoid changing permissions through a second controller during a turn. Bash asks for a one-time decision with `session/request_permission`. Unknown choices, cancellation and client errors do not grant permission. Other built-in tools keep their own rules; MCP tools have no Wing approval path. The T3 runtime policy does not sandbox the gateway.
- With `elicitation.form` Wing sends ordinary questions together using `elicitation/create`. Answers are matched by question ID. Clients without forms receive one permission card per question. This fallback can select one listed answer or leave the question unanswered. Use a form-capable client for free text and multiple choices.
- `usage_update.used` and `size` are the current context occupancy and window. Per-turn `usage` is on the v1 prompt response or v2 idle update when the gateway reports counts. Input includes cache hits. `totalTokens` sums input and output across the turn's model calls. Wing supplies no estimated cost.
- `max_turn_requests` indicates the model-call limit. `max_tokens` indicates a truncated final reply. Provider filtering is reported as an error because Wing retains the conversation. A v2 idle update can include both an error and the usage of earlier calls in the same turn. A provider failure produces an error on the v1 request or an idle `error` with details after v2 acknowledgement. Concurrent sessions have separate cancellation and completion. If another client is already waiting for an answer, Wing rejects new ACP prompts. Answer the pending question in its original client or interrupt that turn in Wing before retrying. A queued input behind another client's active generation can only interrupt after it joins a turn. Reconnect and load history if the gateway stream fails.
- Tool results keep text, success or failure, and image captions. This includes MCP text and inline image results and results from ordinary remote tool hosts. For local prompts and history Wing reads previews through the session media endpoint, checks the content ID, length and MIME type, and includes available image blocks. Reads have a 16 MiB combined byte budget and a three-second window per result or replay. Unavailable previews carry a text notice. Live turns started by other clients have captions only. T3 may render images as text. Existing user images appear as numbered captions.

If a model emits a batch with a missing, blank or duplicate tool call ID, Wing rejects the entire batch before dispatch. Later batches may reuse an ID. A Bash approval must match the current call and its command. If a directed answer fails, check the reported error and the Wing session before retrying.

With T3's provider continuations enabled, another client's live turn can open a continuation. Wing reports its v2 idle outcome unless a local prompt is already waiting in that session. Mixed input batches preserve image captions separately from the local echo. If another client settles an open question, Wing exits the action state and sends a notice. T3 Code `84a68cf2` can keep its approval card open until you dismiss it. Dismiss that stale card with **Decline**. Wing does not resend approval.

## Reproduce the protocol tests

Build both binaries with `make build` and prepare the [Probe environment](../AGENTS.md). The following command uses the real local processes and a scripted provider in isolated temporary workspaces.

```sh
WING_BIN="$PWD/target/debug/wing" WING_GATEWAY_BIN="$PWD/target/go/wing-gateway" \
  uv run --project libs/wing-probe --locked python -m pytest -q \
  libs/wing-probe/scenarios/test_acp_protocol.py libs/wing-probe/scenarios/test_acp_live.py \
  libs/wing-probe/scenarios/test_acp_mcp.py
```

The fixed frames exercise both generations, including the T3 initialization offer, permission outcomes, form answers, replay, tool diffs, concurrent cancellation and provider failure. The Rust `acp_e2e` suite separately covers gateway stream loss and session-specific image previews.
