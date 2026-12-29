# Using MCP tools from T3 Code with Wing

Wing can use the MCP servers an [ACP client](acp.md) supplies when it opens a session. **Start with no trust flags.** A session with no injected servers works as usual. Wing rejects an unapproved server list before launching a program or connecting to the bridge. A T3 thread can include `t3-code` even when you have no custom MCP servers.

## Connect T3 Code

1. Install matching versions of `wing` and `wing-gateway` on the machine running the T3 server. Check `wing acp --help` there. Configure the Wing model and workspace first.
2. In T3 Code, add a provider with **Enter manually → Agent source → Local command**. Set the command to the Wing executable. Use an absolute path if the server has a different `PATH` from your terminal.
3. To trust T3's built-in bridge, enter these three arguments, one per line. Grant this only to a client whose server, thread settings and tool approval policy you trust. T3 can automatically answer permission requests.

   ```text
   acp
   --trust-mcp-acp
   t3-code
   ```

4. Select that provider and a model in a new thread. Ask for a tool the thread actually exposes. Check the server, tool and arguments in the approval request. Verify the tool output in the thread. A successful provider probe can run with no tools, so it cannot verify the bridge.

The corresponding T3 local registry entry uses separate command and argument fields. Replace the example executable path with your installation.

```json
{
  "providerInstances": {
    "wing-local": {
      "driver": "acpRegistry",
      "displayName": "Wing",
      "enabled": true,
      "config": {
        "source": "local",
        "commandPath": "/opt/wing/bin/wing",
        "commandArgs": ["acp", "--trust-mcp-acp", "t3-code"]
      }
    }
  }
}
```

The trust flag permits only the ACP entry with `name` and `serverId` both equal to `t3-code`. The client owns the upstream endpoint and authentication. Wing uses `mcp/connect`, `mcp/message` and `mcp/disconnect`. A server that uses the same name with a local command still needs a separate stdio grant.

## Grant a local stdio server

A local server starts when a matching session opens, before any tool approval. The program runs with your operating system permissions. Keep the trust file, executable, scripts and dependencies outside directories other people or the agent can modify. Use trusted programs that stay in the foreground. Process isolation here covers environment and lifetime. It does not restrict filesystem or network access.

Create a private JSON file such as `/home/alice/.config/wing/trusted-mcp.json`. On Unix the file must be regular, owned by you or root, have no group or other permissions (`chmod 600`), and the final path component must not be a symlink. Use a separate entry for each server. The following example assumes an installed local reference server.

```json
[
  {
    "name": "reference",
    "command": "/opt/reference/bin/reference-mcp",
    "args": ["--index", "/opt/reference/index"],
    "env": [{"name": "LANG", "value": "C.UTF-8"}]
  }
]
```

Add two arguments to the T3 command array, `--trust-mcp-stdio` and the absolute file path. Keep the ACP grant if T3 supplies its built-in bridge as well. For a client using just this local server, the equivalent terminal command is

```sh
wing acp --trust-mcp-stdio /home/alice/.config/wing/trusted-mcp.json
```

Wing reads the file once at startup. The client's server name, absolute program path, ordered arguments and ordered environment pairs must match exactly, including empty arrays. Duplicate server or variable names fail validation. There is no wildcard, shell expansion or inherited environment. The working directory is `/` on Unix. Wing discards child stderr and excludes raw ACP frames from its logs. A cold gateway strips `T3_ACP_MCP_*` and `T3CODE_THREAD_ID` from the inherited environment. Do not put secrets in program arguments, tool descriptions, schema defaults, tool input or output. Those tool declarations go to the model and actual tool use appears in normal session events and history. Trust only servers that keep credentials out of these fields.

Each call requests `allow_once` or `reject_once` through the ACP client. Missing, cancelled, invalid or failed answers cannot authorize a call. To revoke a server, close the session or reactivate it with the updated server list. To revoke launch grants, remove the startup option or edit the private file and restart the ACP process. The approval title includes a JSON object with the server, tool and arguments. Backticks appear as `\u0060` in that object so T3 displays the whole approval. Wing sends the original strings to the server.

Stop cancels pending approvals and calls in Wing. The T3 adapter also stops its own pending HTTP calls on a user Stop. On a gateway timeout Wing stops waiting and sends an ACP cancellation request. A client may ignore that request, and an external tool may already have performed side effects. If a stdio write is still pending on cancellation, Wing closes the connection and terminates the process group on Unix. Reactivate the session before retrying.

## Supported protocols and limits

| Client or operation | Behavior |
| --- | --- |
| Stable ACP v1 | `session/new`, `session/load` and `session/resume` accept stdio entries in the file shape above. Wing does not advertise the v1 native MCP carrier. |
| Draft ACP v2 | Tested with T3 Code `84a68cf2`. `session/new` and `session/resume` accept stdio entries with `"type":"stdio"` and T3's `"type":"acp"` bridge using `connectionId`. Drafts using a different carrier require a matching client. |
| HTTP, SSE, URL and other transports | Unsupported entries reaching Wing fail the activation. T3 may omit HTTP entries before sending. Wing makes no direct HTTP connection to an MCP server. |
| Session permissions | [Single-prompt WebSocket tools](../gateway/README.md#websocket-单轮工具) require an unrestricted template and a session without an explicit `tools` override. Restricted sessions, including `--tools` lists, cannot gain MCP tools this way. Use an authorized WS client with user-message access. |
| Discovery and refresh | Wing initializes each server, sends `notifications/initialized` and reads all `tools/list` pages. Descriptions and object input schemas reach the model under safe aliases. The server must validate arguments against its schema. When Wing receives `notifications/tools/list_changed`, it refreshes on the next prompt. A change during pagination discards the candidate list. Up to three attempts share the original time budget. Failed refreshes block that prompt and retry on the next one. |
| Numbers | Wing checks each original JSON page and private call before conversion. A number that cannot round-trip without losing precision rejects the entire page or fails that call before asking permission. The T3 proxy also rejects negative zero and integers outside −9,007,199,254,740,991 to 9,007,199,254,740,991 in arguments, including nested values. A direct stdio server can receive larger exact integers. Use strings for identifiers when the schema permits. Wing cannot recover precision already lost before it receives a page. |
| Lifetime | An in-flight prompt keeps its list. A new activation replaces the connections and list. Empty or omitted lists clear the injection where permitted. Close, ACP EOF and loss of the gateway connection revoke routes. Reopen the session with its server list after disconnect. Wing never registers the tools globally. |
| Results | Text blocks are joined with newlines. Wing ignores optional `annotations` and `_meta` on text and image blocks. Inline images keep their relative order. Failures can include both. The [remote image limits](../gateway/README.md#远程工具的图片结果) apply. Local paths, resource blocks, audio and structured-only results are unsupported. Extra structured data alongside ordinary content is not projected. Prompt attachments retain Wing's normal ACP restrictions. |
| Size and time | The prompt and declarations must fit a single 16 MiB gateway message. Stdio responses are newline-delimited JSON with a 16 MiB line limit. Setup (including replacement) and refresh each have a 20 second budget. Disconnecting all servers shares a two-second timeout, including cleanup after a failed setup. A process still being reaped can outlive that timeout. Tool calls and approvals share the gateway's remote tool timeout. |

If `session/close` fails and Wing restores the subscription, the existing MCP connections and catalog stay in place. If restoring the subscription also fails, reopen the session. If an already attached session fails during MCP replacement on load or resume, it can still receive `session/update` notifications. Wing discards the failed activation and blocks prompts until you successfully load or resume again. Supply the desired servers again, or explicitly pass an empty list to continue without MCP.

T3 Code `84a68cf2` forwards matching MCP responses. Extra upstream SSE notifications may never reach Wing, and the registry adapter can expose a fixed tool list. Reopen or resume the session with the current server list to discover changes when notifications are unavailable.

If T3 reports MCP access denied, inspect the actual provider arguments and the selected transport. Check the complete server list when one grant appears correct. Wing validates every entry before starting any of them. If the gateway reports a restricted tool list, check the session template and explicit overrides with the operator. Do not expand an existing session's permissions to work around a failed activation.
