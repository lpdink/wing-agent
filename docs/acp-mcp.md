# Using MCP tools from ACP clients with Wing

`wing acp` owns the MCP upstream connections and published catalog for the lifetime of its Gateway connection. It launches or connects the servers an ACP client supplies when it opens or resumes a session, and reuses an online upstream with the same canonical identity across sessions. **Starting `wing acp` trusts that client's MCP servers. Client-supplied stdio programs run with the current OS user's permissions, and MCP tool calls need no Wing secondary confirmation.**

There is no trusted-server file, startup trust flag, allowlist or per-call permission card. A new session that supplies no servers starts with its configured Wing tools. Do not put credentials in server arguments, tool descriptions, schemas, inputs or results: declarations reach the model and calls and results appear in normal session events and history. Startup environment is used only to launch the child and is not written to session history.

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

T3 may supply its built-in `t3-code` bridge automatically or any other supported `mcpServers` entry. For draft v2 ACP entries Wing sends the received `serverId` in `mcp/connect`.

## Stable host names

Each `wing acp` process connects to the gateway with its own `client_id`. Its logical MCP namespace determines which tool references can be restored after the client restarts the process. Wing resolves that namespace once at startup, in this order.

1. `wing acp --host-id design-mac` publishes as `design-mac`. The name is public. It must be nonempty, contain no dots, have no surrounding whitespace and differ from `default`.
2. Set `WING_ACP_HOST_ID_ENV` in the launcher to a comma-separated list of environment variable names, for example `THREAD_ID,WORKSPACE_ID`. Wing trims each key and skips empty keys and missing or blank values. It uses the first match, with no shell expansion or recursive lookup. The namespace is `acp-` plus the first 32 lowercase hex characters of SHA-256 over the key, a NUL byte and the untrimmed value. Use stable identifiers and ensure the launching process inherits the variables. The digest is for naming and provides no authorization.
3. Without a match, Wing generates an independent name for the process. Anonymous hosts work concurrently and keep their names across local MCP restarts. A newly started anonymous ACP process cannot restore the previous process's references.

Give independent sources different names, including concurrent threads. When processes share a name, a successful full registration from a newer connection takes over new calls. Calls already sent stay with the original connection. Launching an ACP process alone does not take over a catalog. A stable name allows recovery once the same tools are registered again. The client must restart `wing acp` if it exits.

For a T3 deployment that supplies a stable `T3CODE_THREAD_ID` per thread, configure the environment of the launcher that starts `wing acp`.

```sh
export WING_ACP_HOST_ID_ENV=T3CODE_THREAD_ID
```

This is a deployment example. Wing reads only the keys you configure. Check that the process inherits the variable and that separate threads have distinct values. If a session still selects a random reference from an earlier process, find the new reference with `wing tools`, then run `wing update SESSION_ID --tools-remove OLD_HOST.OLD_ALIAS --tools-add NEW_HOST.NEW_ALIAS`. Wing cannot infer which source owned the previous reference.

## Supported servers

| Client or operation | Behavior |
| --- | --- |
| Stable ACP v1 | `session/new`, `session/load` and `session/resume` accept stdio entries, with `type` omitted or `"stdio"`. Wing does not advertise the v1 native ACP carrier. |
| Draft ACP v2 | Accepts `"type":"stdio"` entries and `"type":"acp"` entries with `name` and `serverId`. The client owns the upstream ACP endpoint and authentication; Wing uses `mcp/connect`, `mcp/message` and `mcp/disconnect`. |
| HTTP, SSE, URL and other transports | Unsupported entries fail activation with an invalid-request error. T3 may omit HTTP entries before sending. Wing makes no direct HTTP or SSE connection to an MCP server. |
| Validation | Server names must be non-empty, unique within the activation and free of control characters. Stdio commands must be absolute paths; arguments cannot contain NUL; environment names must be non-empty, unique and free of `=` or NUL. Extra or missing protocol fields fail validation. For `session/new`, a launch or discovery failure fails the request. See [recovery](#recover-an-upstream-connection) for existing sessions. |

A local stdio server starts when the host first needs that canonical launch specification. Wing clears the inherited environment, applies only the supplied `env` pairs, uses `/` as the working directory on Unix, discards child stderr and runs the child in its own process group. The program runs as your user with its filesystem and network permissions; Wing does not sandbox it. Use programs that stay in the foreground and do not rely on shell expansion or inherited variables.

## Discovery, selection and refresh

Wing initializes each upstream, sends `notifications/initialized` and reads every `tools/list` page. Descriptions and complete object `inputSchema` values reach the model. Each safe alias includes a digest of the logical host name, transport, server name, ACP `serverId` when present and original tool name. Two hosts publishing identical tools can be selected together. Changing a connection ID, stdio command, arguments or environment across process restarts leaves the alias stable. Use a new logical name for incompatible inputs or a different tool.

Within one process, sessions can reuse the same ACP server name and `serverId`, or the same stdio server name and launch settings. Stdio has no separate server ID. Wing rejects a different launch configuration for an already hosted stdio name. Give parallel programs distinct server names or separate host IDs. To rotate credentials for that name, start a replacement ACP process with the same logical host ID and updated settings.

`session/new` adds the tools supplied by that request to the new session, including when a template or `--tools` restricts the starting list. Loading or resuming an existing session can publish servers but preserves the session's tool references, even with an empty `mcpServers` list. Prompts and catalog changes never edit selections. Use `wing tools` to find the online `HOST.TOOL` reference. Select it with `wing update SESSION_ID --tools-add HOST.TOOL` or remove it with `wing update SESSION_ID --tools-remove HOST.TOOL`. An explicit removal persists across resume and reconnect.

`notifications/tools/list_changed` triggers a background refresh. A change during initial discovery or refresh discards the candidate and restarts pagination. Up to three attempts share the setup budget. Wing logs failed catalog refreshes and retries them with backoff over the existing connection. A refresh does not block chat or require another prompt.

Within an ACP process, Wing remembers each published alias's input schema across refreshes, removals and stdio restarts. The input comparison ignores whitespace between JSON tokens and object property order at every level. Array order and exact numeric values matter. Wing preserves the original schema order for publication. If the input changes, that tool is withheld until the server restores the original schema or uses a new name. Description changes and other tools can still refresh. The full registration, including all upstreams, must fit in 16 MiB. If an update exceeds that limit, Wing logs the combined catalog error, keeps compatible tools from the previous catalog and retries with backoff. After the gateway reports that a newer process has taken over, the old process stops publishing and can still finish calls already sent.

Each original JSON listing page and call is checked before conversion. A number that cannot round-trip without losing precision rejects that page or fails that call before dispatch. Arguments sent to an ACP proxy server also reject negative zero and integers outside the JavaScript safe range (−9,007,199,254,740,991 to 9,007,199,254,740,991), including nested values. Direct stdio servers can receive larger exact integers. Use strings for identifiers when the schema permits. Wing cannot recover precision already lost before a page or call reaches it.

## Permissions

MCP tools execute directly through `tools/call`, including in non-YOLO sessions. Wing sends no `session/request_permission` for MCP discovery or calls and requires no `allow_once` or `reject_once` answer. Ordinary Bash confirmation, user questions (`elicitation/create` or its permission fallback), ACP submission confirmation and cancellation ordering are unchanged. Upstream MCP server interactions remain on their own transport between the server and the ACP client.

## Recover an upstream connection

**Loading or resuming a session.** Even in a new `wing acp` process, Wing can open an existing session while a supplied MCP server is temporarily unavailable. Wing tries missing upstreams in parallel with a shared one-second discovery budget. It registers the ready tools before completing the restore. Wing logs temporary connection failures and retries in the background. They add no text or notifications to the ACP session. Use `wing tools` to check availability. If the agent calls a selected tool while it is offline, the call returns a failed tool result. Invalid declarations, gateway failures and cancellation still surface as errors.

The host retries each unavailable upstream independently, starting after 250 ms and backing off to at most 15 seconds between attempts. Repeated resumes share the same retry. Once registration succeeds, existing consumers can call the matching tools again without a prompt, another resume or a selection change. Explicit removals stay in effect. `session/new` requires successful initial discovery of its supplied servers.

**Local stdio server.** If a running child exits, Wing withdraws its tools and restarts the child in the background. You can load or resume an existing session with the same server settings and continue chatting during the restart. Its selected tools remain unchanged. A `session/new` request that needs this server fails while it is restarting. Check the server, wait for its catalog to reappear in `wing tools`, then retry `session/new`.

**Client-side ACP proxy.** Wing retries a failed initial `mcp/connect` during session recovery. Once a proxy connection is established, the protocol has no dedicated signal for its loss. A JSON-RPC error fails the individual request. Even if calls repeatedly return `MCP client request failed`, the catalog may remain visible in `wing tools`. A catalog refresh, load or resume in the same process reuses the proxy connection.

If the client cannot restore the proxy connection itself, follow these steps.

1. Restart `wing acp` through the client with the same logical `host_id`. Reuse the original `--host-id` or ensure the launcher supplies the same selected environment key and value.
2. Resume the original session and supply the same `mcpServers` entry, including its `name` and `serverId`. The new process sends `mcp/connect` and registers the discovered tools.
3. Verify recovery with a new, safe tool call. Matching references work for existing consumers without a session update. For an anonymous host, explicitly replace the old references as described under [Stable host names](#stable-host-names).

## Lifetime, disconnects and results

- Closing a session leaves host-owned upstreams available to other consumers. Host exit, ACP EOF and gateway connection loss withdraw the host. In-flight calls can fail with an unknown outcome. Wing never resends them.
- `GET /api/session/info` reports selected references in `tool_refs` and currently resolved names in `tools`. Offline tools remain selected. Calls while unavailable return a failed tool result and the agent can continue. When a matching tool returns, the next call can reach it without a session update. Ordinary chat also works during upstream failures.
- Host availability does not change the model's tool declarations or add messages. An explicit change during an active conversation updates execution permissions and adds a system reminder. The model's declaration list stays fixed until a successful Compact adopts the current selection, including known offline declarations.
- A failed close that restores the subscription keeps the existing catalog. If the subscription cannot be restored, reopen the session. A failed load or resume on an already attached session leaves its prior selection and prompt access intact.
- For ACP v2, the host-level `session/prompt` acknowledgement barrier holds MCP `tools/call` dispatch until every committed local prompt's `messageId` response has been sent. Ordinary tool calls carry no session attribution, so another ACP session in the same `wing acp` process waits on the same host barrier while a prompt is committed but unacknowledged; the barrier does not block the event pump or prompt handling and ACK delivery.
- Text blocks are joined with newlines; inline images keep their relative order and failures can include both. Optional `annotations` and `_meta` on text and image blocks are ignored. The [remote image limits](../gateway/README.md#远程工具的图片结果) apply. Resource blocks, local paths, audio and structured-only results are unsupported; extra structured data alongside ordinary content is not projected.
- Prompt declarations must fit a single 16 MiB Gateway message. Stdio responses are newline-delimited JSON with a 16 MiB line limit. New-session setup, background connection attempts and catalog refreshes each have a 20-second budget. Disconnecting all servers shares a two-second cleanup budget. A process still being reaped can outlive that timeout. Tool calls use the Gateway's `gateway.remote_tool_timeout`; on timeout or interruption Wing sends an upstream cancellation request and ignores a late reply. If a stdio write is still blocked during cancellation, Wing closes the connection and terminates the process group on Unix.

T3 Code `84a68cf2` forwards matching MCP responses. Extra upstream SSE notifications may never reach Wing, and the registry adapter can expose a fixed tool list. If notifications are unavailable, restart the ACP process with a stable host name and supply the current servers on resume to rediscover their tools.
