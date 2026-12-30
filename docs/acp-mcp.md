# Using MCP tools from ACP clients with Wing

`wing acp` owns the MCP upstream connections and published catalog for the lifetime of its Gateway connection. It launches or connects the servers an ACP client supplies when it opens or resumes a session, and reuses an online upstream with the same canonical identity across sessions. **Starting `wing acp` trusts that client's MCP servers. Client-supplied stdio programs run with the current OS user's permissions, and MCP tool calls need no Wing secondary confirmation.**

There is no trusted-server file, startup trust flag, allowlist or per-call permission card. A session that supplies no servers works with its normal Wing tools. Do not put credentials in server arguments, tool descriptions, schemas, inputs or results: declarations reach the model and calls and results appear in normal session events and history. Startup environment is used only to launch the child and is not written to session history.

## Connect T3 Code

Configure the T3 provider command as `wing` with `acp` as the only argument. No MCP trust arguments are needed.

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

T3 may supply its built-in `t3-code` bridge automatically or any other supported `mcpServers` entry. For draft v2 ACP entries Wing sends the received `serverId` in `mcp/connect`; it does not hardcode `t3-code`. Upstream identity is the ACP server name plus `serverId`, or the canonical stdio launch specification (name, command, arguments and environment). Session close, load and resume only change that session's association and selected tool refs; they do not stop a still-online host upstream other sessions or external consumers use.

## Supported servers

| Client or operation | Behavior |
| --- | --- |
| Stable ACP v1 | `session/new`, `session/load` and `session/resume` accept stdio entries, with `type` omitted or `"stdio"`. Wing does not advertise the v1 native ACP carrier. |
| Draft ACP v2 | Accepts `"type":"stdio"` entries and `"type":"acp"` entries with `name` and `serverId`. The client owns the upstream ACP endpoint and authentication; Wing uses `mcp/connect`, `mcp/message` and `mcp/disconnect`. |
| HTTP, SSE, URL and other transports | Unsupported entries fail activation with an invalid-request error. T3 may omit HTTP entries before sending. Wing makes no direct HTTP or SSE connection to an MCP server. |
| Validation | Server names must be non-empty, unique within the activation and free of control characters. Stdio commands must be absolute paths; arguments cannot contain NUL; environment names must be non-empty, unique and free of `=` or NUL. Extra or missing protocol fields fail validation. Launch failures are reported separately as activation failures. |

A local stdio server starts when the host first needs that canonical launch specification. Wing clears the inherited environment, applies only the supplied `env` pairs, uses `/` as the working directory on Unix, discards child stderr and runs the child in its own process group. The program runs as your user with its filesystem and network permissions; Wing does not sandbox it. Use programs that stay in the foreground and do not rely on shell expansion or inherited variables.

## Discovery, selection and refresh

Wing initializes each upstream, sends `notifications/initialized`, and reads all `tools/list` pages. Descriptions and complete object `inputSchema` values reach the model under safe aliases whose hash includes the upstream identity; two sessions using the same server and tool names with different `serverId` or launch specifications publish distinct tools and dispatch to the matching upstream. Schema and route always come from the same catalog item. The server remains responsible for validating arguments against its schema.

Tools are registered through the ordinary Gateway remote tool host API and appear in `wing tools`. Session A, the ACP session that activated the servers, explicitly selects its supplied tool refs so its first prompt can call them, including when its template omits some built-in tools or the process started with an explicit `--tools` list. Selection sync is incremental through `tools_add` and `tools_remove`: the first activation adds its refs, later changes only add `new - old` and remove `old - new` refs that are still selected. It never overwrites offline selections from other hosts and never resurrects refs the user removed. Other sessions do not gain tools automatically: inspect `wing tools` and update an existing session explicitly, for example `wing update SESSION_ID --tools Read,<host>.<tool>`. A session may select the same tool alongside others; removing tools or closing one consumer does not affect another consumer while the shared host stays online.

When Wing receives `notifications/tools/list_changed`, the host refreshes that upstream in the background without waiting for a source ACP prompt. A change during pagination discards the candidate list and restarts the refresh; up to three attempts share the setup budget. A failed refresh or catalog sync keeps the host dirty and retries on the next prompt, operation or call, where the failure is visible. A failed activation discards newly opened connections and does not publish a partial catalog.

Each original JSON listing page and call is checked before conversion. A number that cannot round-trip without losing precision rejects that page or fails that call before dispatch. Arguments sent to an ACP proxy server also reject negative zero and integers outside the JavaScript safe range (−9,007,199,254,740,991 to 9,007,199,254,740,991), including nested values. Direct stdio servers can receive larger exact integers. Use strings for identifiers when the schema permits. Wing cannot recover precision already lost before a page or call reaches it.

## Permissions

MCP tools execute directly through `tools/call`, including in non-YOLO sessions. Wing sends no `session/request_permission` for MCP discovery or calls and requires no `allow_once` or `reject_once` answer. Ordinary Bash confirmation, user questions (`elicitation/create` or its permission fallback), ACP submission confirmation and cancellation ordering are unchanged. Upstream MCP server interactions remain on their own transport between the server and the ACP client.

## Lifetime, disconnects and results

- Upstream connections and catalog entries belong to the `wing acp` host connection, not to a source ACP session activation. Session `close`, `load` and `resume` only release or update that session's association and selected refs. Host exit, ACP EOF, gateway connection loss, process exit or an actual upstream disconnect withdraws the corresponding routes and catalog entries and aborts in-flight calls; late replies are ignored and cannot settle a new call.
- Tool declarations for the next turn reflect the actually available set. `GET /api/session/info` reports the stable selection in `tool_refs` (including temporarily offline or unresolved refs) and the resolved declaration names in `tools`. Stable selected references, calls and results remain in history; connection objects and startup environment are ephemeral. Wing does not inject full tool schemas into user messages when hosts appear or disappear.
- A host stays registered while the `wing acp` process remains connected, even after its source ACP session closes. One consumer session exiting does not stop a still-online shared host. If a host renames a tool so its effective LLM name conflicts with another selected tool, Wing keeps the unconflicted tools, disables the conflicting item and reports a warning notice. After host loss, reconnect or re-register before selecting a new tool ref.
- If `session/close` fails and Wing restores the subscription, the existing MCP connections and catalog stay in place. If restoring the subscription also fails, reopen the session; the host-owned upstreams remain online. If an already attached session fails during replacement on load or resume, it can still receive `session/update` notifications, and prompts are blocked until a successful load or resume supplies the servers again.
- For ACP v2, the host-level `session/prompt` acknowledgement barrier holds MCP `tools/call` dispatch until every committed local prompt's `messageId` response has been sent. Ordinary tool calls carry no session attribution, so another ACP session in the same `wing acp` process waits on the same host barrier while a prompt is committed but unacknowledged; the barrier does not block the event pump or prompt handling and ACK delivery.
- Text blocks are joined with newlines; inline images keep their relative order and failures can include both. Optional `annotations` and `_meta` on text and image blocks are ignored. The [remote image limits](../gateway/README.md#远程工具的图片结果) apply. Resource blocks, local paths, audio and structured-only results are unsupported; extra structured data alongside ordinary content is not projected.
- Prompt declarations must fit a single 16 MiB Gateway message. Stdio responses are newline-delimited JSON with a 16 MiB line limit. Setup and refresh each have a 20 second budget; disconnecting all servers shares a two-second cleanup budget. A process still being reaped can outlive that timeout. Tool calls use the Gateway's `gateway.remote_tool_timeout`; on timeout or interruption Wing sends an upstream cancellation request and ignores a late reply. If a stdio write is still blocked during cancellation, Wing closes the connection and terminates the process group on Unix.

T3 Code `84a68cf2` forwards matching MCP responses. Extra upstream SSE notifications may never reach Wing, and the registry adapter can expose a fixed tool list. Reopen or resume the session with the current server list to discover changes when notifications are unavailable.
