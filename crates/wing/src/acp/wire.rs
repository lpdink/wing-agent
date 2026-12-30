//! ACP generations share method names. Decode only after connection negotiation.

use std::collections::HashSet;
use std::path::PathBuf;

use agent_client_protocol::schema::{ProtocolVersion, v1, v2};
use agent_client_protocol::{Client, ConnectionTo, Error, UntypedMessage};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{mcp, translate};

#[derive(Clone)]
pub(super) struct Peer {
    pub cx: ConnectionTo<Client>,
    pub v2: bool,
}

pub(super) enum Request {
    New(PathBuf, Vec<mcp::Server>),
    Restore {
        id: v1::SessionId,
        cwd: PathBuf,
        replay: bool,
        load: bool,
        servers: Vec<mcp::Server>,
    },
    List(v1::ListSessionsRequest),
    Config(v1::SetSessionConfigOptionRequest),
    Close(v1::SessionId),
    Prompt {
        id: v1::SessionId,
        text: String,
        echo: Option<Vec<v2::ContentBlock>>,
    },
}

/// Clients such as T3 present message directly. Never interpolate activation parameters or configuration.
pub(super) fn invalid(reason: &'static str) -> Error {
    Error::new(-32602, reason).data(reason)
}

pub(super) fn failure(reason: &'static str) -> Error {
    Error::new(-32603, reason).data(reason)
}

/// Gateway bodies, transport URLs and error sources may contain private configuration.
pub(super) fn gateway_diagnostic(
    operation: &'static str,
    err: &wing_api_client::ApiClientError,
) -> String {
    use wing_api_client::ApiClientError::*;
    let cause = match err {
        Api { status, .. } => format!("HTTP {status}"),
        UnexpectedStatus { status, .. } => format!("unexpected HTTP {status}"),
        Transport(err) if err.is_timeout() => "gateway timeout".into(),
        Transport(_) | Connection(_) => "gateway connection failed".into(),
        Deserialize(_) => "invalid gateway response".into(),
        TooLarge { .. } => "gateway response too large".into(),
        InvalidApiKey(_) => "invalid gateway authorization header".into(),
    };
    tracing::warn!(operation, %cause, "acp: gateway request failed");
    cause
}

fn turn_failure(reason: &str) -> Error {
    let reason = reason.trim();
    let sensitive = [
        "authorization",
        "bearer",
        "password",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "sk-",
        "cookie",
        "credential",
    ];
    let safe = |text: &str| {
        let lower = text.to_ascii_lowercase();
        !sensitive.iter().any(|key| lower.contains(key))
    };
    let public = if let Some((status, detail)) = reason
        .strip_prefix("LLM API error ")
        .and_then(|s| s.split_once(" for url "))
        && status.len() == 3
        && status.bytes().all(|b| b.is_ascii_digit())
    {
        // The transport includes the provider URL and an arbitrary response body. Keep short error codes only.
        let mut message = format!("Model provider returned HTTP {status}");
        if let Some((_, code)) = detail.split_once(": ")
            && code.len() <= 64
            && code.contains('-')
            && safe(code)
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            message.push_str(" (");
            message.push_str(code);
            message.push(')');
        }
        message
    } else if reason.is_empty()
        || !safe(reason)
        || reason.contains(['/', '=', ':', '{', '}', '\n', '\r'])
    {
        let category = if reason.is_empty() {
            "empty"
        } else if !safe(reason) {
            "sensitive"
        } else {
            "unstructured"
        };
        tracing::warn!(category, "acp: turn failed with a non-public reason");
        return failure("Wing could not complete this turn. Check the gateway and model provider.");
    } else {
        reason.chars().take(512).collect()
    };
    Error::new(-32603, public.clone()).data(public)
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| invalid("invalid ACP request parameters"))
}

pub(super) fn encode(value: impl Serialize) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(Error::into_internal_error)
}

/// For fields with identical wire representations in both schemas.
pub(super) fn convert<T: DeserializeOwned>(value: impl Serialize) -> Result<T, Error> {
    serde_json::from_value(encode(value)?).map_err(Error::into_internal_error)
}

pub(super) fn initialize(params: Value) -> Result<(bool, v1::InitializeRequest), Error> {
    // T3 sends both generations. A v1 client can offer a higher protocolVersion without v2 info. Reply v1.
    if params["protocolVersion"].as_u64().is_some_and(|v| v >= 2) && params.get("info").is_some() {
        let request: v2::InitializeRequest = decode(params)?;
        let capabilities = v1::ClientCapabilities::new().elicitation(convert::<
            Option<v1::ElicitationCapabilities>,
        >(
            request.capabilities.elicitation,
        )?);
        Ok((
            true,
            v1::InitializeRequest::new(ProtocolVersion::V2)
                .client_info(convert::<v1::Implementation>(request.info)?)
                .client_capabilities(capabilities),
        ))
    } else {
        Ok((false, decode(params)?))
    }
}

fn fields(params: &Value, allowed: &[&str]) -> Result<(), Error> {
    if params
        .as_object()
        .into_iter()
        .flat_map(|p| p.keys())
        .any(|key| key.as_str() != "_meta" && !allowed.contains(&key.as_str()))
    {
        return Err(invalid(
            "Unsupported ACP parameter. Check the method and negotiated protocol version.",
        ));
    }
    Ok(())
}

// Both schemas default some malformed options and skip unknown MCP transports.
// Validate the raw arrays before serde can turn them into empty lists.
fn activation(params: &Value, new: bool, replay: bool) -> Result<(), Error> {
    if let Some(value) = params.get("additionalDirectories")
        && !value.as_array().is_some_and(Vec::is_empty)
    {
        return Err(invalid(
            "additionalDirectories is unsupported. Use a single workspace.",
        ));
    }
    if new {
        fields(params, &["cwd", "mcpServers", "additionalDirectories"])
    } else if replay {
        fields(
            params,
            &[
                "sessionId",
                "cwd",
                "mcpServers",
                "additionalDirectories",
                "replayFrom",
            ],
        )
    } else {
        fields(
            params,
            &["sessionId", "cwd", "mcpServers", "additionalDirectories"],
        )
    }
}

fn valid_server_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.contains(char::is_control)
}

fn check_mcp_keys(entry: &Value, allowed: &[&str]) -> Result<(), Error> {
    let object = entry
        .as_object()
        .expect("MCP entry shape was checked before key validation");
    if object
        .keys()
        .any(|key| !allowed.contains(&key.as_str()) && key != "_meta")
    {
        return Err(invalid("Unsupported MCP server field in mcpServers."));
    }
    Ok(())
}

fn stdio_spec(
    name: String,
    command: PathBuf,
    args: Vec<String>,
    mut env: Vec<(String, String)>,
) -> Result<mcp::Server, Error> {
    if !valid_server_name(&name) {
        return Err(invalid("Invalid MCP server name in mcpServers."));
    }
    if command.as_os_str().is_empty()
        || !command.is_absolute()
        || command.to_str().is_none_or(|path| path.contains('\0'))
    {
        return Err(invalid("MCP stdio command must be an absolute path."));
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(invalid("Invalid MCP stdio argument in mcpServers."));
    }
    let mut names = HashSet::new();
    for (key, value) in &env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') || !names.insert(key)
        {
            return Err(invalid("Invalid MCP stdio environment in mcpServers."));
        }
    }
    env.sort_unstable();
    Ok(mcp::Server::Stdio(mcp::StdioSpec {
        name,
        command,
        args,
        env,
    }))
}

fn servers(params: &Value, v2: bool) -> Result<Vec<mcp::Server>, Error> {
    let Some(raw) = params.get("mcpServers") else {
        return Ok(Vec::new());
    };
    let entries = raw
        .as_array()
        .ok_or_else(|| invalid("mcpServers must be an array of MCP servers."))?;
    let mut names = HashSet::new();
    let mut servers = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry["name"]
            .as_str()
            .ok_or_else(|| invalid("Invalid MCP server name in mcpServers."))?;
        if !names.insert(name) {
            return Err(invalid("Duplicate MCP server name in mcpServers."));
        }
        let transport = entry.get("type").and_then(Value::as_str);
        if v2 {
            match transport {
                Some("stdio") => {
                    check_mcp_keys(entry, &["type", "name", "command", "args", "env"])?;
                    let parsed: v2::McpServerStdio = decode(entry.clone())?;
                    let mut env = Vec::with_capacity(parsed.env.len());
                    for variable in parsed.env {
                        env.push((variable.name, variable.value));
                    }
                    servers.push(stdio_spec(parsed.name, parsed.command.0, parsed.args, env)?);
                }
                Some("acp") => {
                    check_mcp_keys(entry, &["type", "name", "serverId"])?;
                    let parsed: v2::McpServerAcp = decode(entry.clone())?;
                    let server_id = parsed.server_id.0.to_string();
                    if !valid_server_name(&parsed.name) || !valid_server_name(&server_id) {
                        return Err(invalid("Invalid ACP MCP server identifier in mcpServers."));
                    }
                    servers.push(mcp::Server::Acp {
                        name: parsed.name,
                        server_id,
                    });
                }
                Some("http" | "sse") => {
                    return Err(invalid(
                        "MCP HTTP/SSE transports are unsupported. Only stdio and ACP (v2) are available.",
                    ));
                }
                _ => {
                    return Err(invalid(
                        "Unsupported MCP server transport in mcpServers. Only stdio and ACP (v2) are supported.",
                    ));
                }
            }
        } else {
            match transport {
                None | Some("stdio") => {
                    check_mcp_keys(entry, &["type", "name", "command", "args", "env"])?;
                    let parsed: v1::McpServerStdio = decode(entry.clone())?;
                    let mut env = Vec::with_capacity(parsed.env.len());
                    for variable in parsed.env {
                        env.push((variable.name, variable.value));
                    }
                    servers.push(stdio_spec(parsed.name, parsed.command, parsed.args, env)?);
                }
                Some("http" | "sse") => {
                    return Err(invalid(
                        "MCP HTTP/SSE transports are unsupported. Only stdio is available.",
                    ));
                }
                Some("acp") => {
                    return Err(invalid("MCP over ACP requires protocol version 2."));
                }
                _ => {
                    return Err(invalid(
                        "Unsupported MCP server transport in mcpServers. Only stdio is supported.",
                    ));
                }
            }
        }
    }
    Ok(servers)
}

impl Peer {
    pub fn decode(&self, msg: UntypedMessage) -> Result<Request, Error> {
        let (method, params) = msg.into_parts();
        match method.as_str() {
            "session/new" => {
                activation(&params, true, false)?;
                let servers = servers(&params, self.v2)?;
                Ok(Request::New(
                    if self.v2 {
                        decode::<v2::NewSessionRequest>(params)?.cwd.0
                    } else {
                        decode::<v1::NewSessionRequest>(params)?.cwd
                    },
                    servers,
                ))
            }
            "session/load" if !self.v2 => {
                activation(&params, false, false)?;
                let servers = servers(&params, self.v2)?;
                let r: v1::LoadSessionRequest = decode(params)?;
                Ok(Request::Restore {
                    servers,
                    id: r.session_id,
                    cwd: r.cwd,
                    replay: true,
                    load: true,
                })
            }
            "session/resume" => {
                activation(&params, false, self.v2)?;
                let servers = servers(&params, self.v2)?;
                let (id, cwd, replay) = if self.v2 {
                    let replay = !params["replayFrom"].is_null();
                    let r: v2::ResumeSessionRequest = decode(params)?;
                    if replay && !matches!(r.replay_from, Some(v2::ReplayFrom::Start(_))) {
                        return Err(invalid("only replayFrom.type=start is supported"));
                    }
                    (v1::SessionId::new(r.session_id.0), r.cwd.0, replay)
                } else {
                    let r: v1::ResumeSessionRequest = decode(params)?;
                    (r.session_id, r.cwd, false)
                };
                Ok(Request::Restore {
                    servers,
                    id,
                    cwd,
                    replay,
                    load: false,
                })
            }
            "session/list" => {
                fields(&params, &["cwd", "cursor"])?;
                if !params["cwd"].is_null()
                    && !params["cwd"]
                        .as_str()
                        .is_some_and(|path| std::path::Path::new(path).is_absolute())
                {
                    return Err(invalid("session/list cwd must be an absolute path"));
                }
                if self.v2 {
                    let r: v2::ListSessionsRequest = decode(params)?;
                    Ok(Request::List(
                        v1::ListSessionsRequest::new()
                            .cwd(r.cwd.map(|p| p.0))
                            .cursor(r.cursor.map(|c| c.0.to_string())),
                    ))
                } else {
                    Ok(Request::List(decode(params)?))
                }
            }
            "session/close" => {
                fields(&params, &["sessionId"])?;
                Ok(Request::Close(if self.v2 {
                    v1::SessionId::new(decode::<v2::CloseSessionRequest>(params)?.session_id.0)
                } else {
                    decode::<v1::CloseSessionRequest>(params)?.session_id
                }))
            }
            "session/set_config_option" => {
                fields(&params, &["sessionId", "configId", "type", "value"])?;
                if !self.v2 && params.get("type").is_some() && params["type"] != "id" {
                    return Err(invalid("expected a select option ID"));
                }
                if self.v2 {
                    let r: v2::SetSessionConfigOptionRequest = decode(params)?;
                    let v2::SessionConfigOptionValue::Id { value } = r.value else {
                        return Err(invalid("expected config type id"));
                    };
                    Ok(Request::Config(v1::SetSessionConfigOptionRequest::new(
                        r.session_id.0,
                        r.config_id.0,
                        v1::SessionConfigValueId::new(value.0),
                    )))
                } else {
                    Ok(Request::Config(decode(params)?))
                }
            }
            "session/prompt" => {
                fields(&params, &["sessionId", "prompt"])?;
                let blocks = params["prompt"]
                    .as_array()
                    .ok_or_else(|| invalid("Expected a prompt array."))?;
                if blocks
                    .iter()
                    .any(|block| !matches!(block["type"].as_str(), Some("text" | "resource_link")))
                {
                    return Err(invalid(
                        "unsupported prompt content; use text or resource_link",
                    ));
                }
                let (r, echo) = if self.v2 {
                    let r: v2::PromptRequest = decode(params)?;
                    (
                        v1::PromptRequest::new(r.session_id.0, convert(&r.prompt)?),
                        Some(r.prompt),
                    )
                } else {
                    (decode::<v1::PromptRequest>(params)?, None)
                };
                let text = translate::flatten_prompt(&r.prompt)
                    .ok_or_else(|| invalid("expected a non-empty text prompt or resource link"))?;
                Ok(Request::Prompt {
                    id: r.session_id,
                    text,
                    echo,
                })
            }
            _ => Err(Error::method_not_found()),
        }
    }

    pub fn cancel_id(&self, params: Value) -> Result<String, Error> {
        fields(&params, &["sessionId"])?;
        if self.v2 {
            Ok(decode::<v2::CancelSessionNotification>(params)?
                .session_id
                .to_string())
        } else {
            Ok(decode::<v1::CancelNotification>(params)?
                .session_id
                .to_string())
        }
    }

    pub fn send(&self, id: &str, update: v2::SessionUpdate) -> Result<(), Error> {
        self.cx
            .send_notification(v2::UpdateSessionNotification::new(id, update))
    }

    pub fn update(&self, id: &v1::SessionId, mut update: v1::SessionUpdate) -> Result<(), Error> {
        if !self.v2 {
            return self
                .cx
                .send_notification(v1::SessionNotification::new(id.clone(), update));
        }
        if let v1::SessionUpdate::UserMessageChunk(chunk)
        | v1::SessionUpdate::AgentThoughtChunk(chunk)
        | v1::SessionUpdate::AgentMessageChunk(chunk) = &mut update
        {
            chunk
                .message_id
                .get_or_insert_with(|| crate::protocol::generate_request_id().into());
        }
        let update = match update {
            v1::SessionUpdate::ToolCall(call) => v2::SessionUpdate::ToolCallUpdate(convert(call)?),
            v1::SessionUpdate::ToolCallUpdate(mut call) => {
                // v2 silently skips invalid content entries, including v1's oldText/newText diffs.
                let content = call.fields.content.take();
                let mut update: v2::ToolCallUpdate = convert(call)?;
                if let Some(entries) = content {
                    update = update.content(
                        entries
                            .into_iter()
                            .map(tool_content)
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                }
                v2::SessionUpdate::ToolCallUpdate(update)
            }
            v1::SessionUpdate::ConfigOptionUpdate(options) => {
                v2::SessionUpdate::ConfigOptionUpdate(v2::ConfigOptionUpdate::new(configs(
                    options.config_options,
                )?))
            }
            other => convert(other)?,
        };
        self.send(&id.0, update)
    }
}

fn tool_content(entry: v1::ToolCallContent) -> Result<v2::ToolCallContent, Error> {
    let v1::ToolCallContent::Diff(diff) = entry else {
        return convert(entry);
    };
    let change = if diff.old_text.is_some() {
        v2::DiffChange::modify(diff.path.clone())
    } else {
        v2::DiffChange::add(diff.path.clone())
    };
    let mut output = v2::Diff::new(vec![change]);
    if diff.path.is_absolute()
        && let Some(path) = diff.path.to_str()
        && !path.contains('\0')
    {
        let path = git_path(path);
        let old_path = if diff.old_text.is_some() {
            path.as_str()
        } else {
            "/dev/null"
        };
        let hunks = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(20))
            .diff_lines(diff.old_text.as_deref().unwrap_or_default(), &diff.new_text)
            .unified_diff()
            .header(old_path, &path)
            .to_string();
        if !hunks.is_empty() {
            output = output.with_patch(v2::DiffPatch::new(format!(
                "diff --git {path} {path}\n{hunks}"
            )));
        }
    }
    Ok(v2::ToolCallContent::Diff(output))
}

fn git_path(path: &str) -> String {
    use std::fmt::Write as _;
    if !path.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\')) {
        return path.to_owned();
    }
    let mut quoted = String::from("\"");
    for byte in path.bytes() {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => write!(quoted, "\\{byte:03o}").expect("writing to a string"),
        }
    }
    quoted.push('"');
    quoted
}

pub(super) fn configs(
    options: Vec<v1::SessionConfigOption>,
) -> Result<Vec<v2::SessionConfigOption>, Error> {
    options
        .into_iter()
        .map(|option| {
            let mut value = encode(option)?;
            value["configId"] = value["id"].take();
            if let Some(entries) = value["options"].as_array_mut() {
                for entry in entries {
                    if let Some(group) = entry.get_mut("group") {
                        let id = group.take();
                        entry["groupId"] = id;
                    }
                }
            }
            serde_json::from_value(value).map_err(Error::into_internal_error)
        })
        .collect()
}

/// A failed turn can still include usage from previous model calls.
pub(super) struct Completion {
    pub reason: Result<v1::StopReason, Error>,
    pub usage: Option<v1::Usage>,
}

impl Completion {
    pub fn from_event(event: &crate::protocol::WingEvent, last_stop: Option<&str>) -> Option<Self> {
        use translate::TurnEnd;
        let reason = match translate::turn_end(event)? {
            TurnEnd::EndTurn => match last_stop {
                Some("max_tokens") => Ok(v1::StopReason::MaxTokens),
                // ACP refusal implies the prompt will be excluded from future context. Wing retains it.
                Some("refusal") => Err(Error::new(
                    -32603,
                    "The provider filtered or refused this response. Wing retained the conversation.",
                )),
                _ => Ok(v1::StopReason::EndTurn),
            },
            TurnEnd::Cancelled => Ok(v1::StopReason::Cancelled),
            TurnEnd::MaxTurnRequests => Ok(v1::StopReason::MaxTurnRequests),
            TurnEnd::Failed(message) => Err(turn_failure(&message)),
        };
        Some(Self {
            reason,
            usage: translate::turn_usage(event),
        })
    }

    pub fn failed(error: Error) -> Self {
        Self {
            reason: Err(error),
            usage: None,
        }
    }
}

impl Peer {
    pub fn mixed_images(&self, id: &str, labels: String) -> Result<(), Error> {
        if self.v2 {
            self.send(
                id,
                v2::SessionUpdate::Notice(v2::Notice::new(v2::NoticeSeverity::Info, labels)),
            )
        } else {
            self.update(
                &v1::SessionId::new(id.to_owned()),
                v1::SessionUpdate::UserMessageChunk(v1::ContentChunk::new(v1::ContentBlock::from(
                    labels,
                ))),
            )
        }
    }

    pub fn accepted(&self, id: &str, uuid: &str, echo: Vec<v2::ContentBlock>) -> Result<(), Error> {
        self.send(
            id,
            v2::SessionUpdate::UserMessage(v2::UserMessage::new(uuid).content(echo)),
        )?;
        self.send(
            id,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(v2::RunningStateUpdate::new())),
        )
    }

    pub fn finish(&self, id: &str, outcome: Completion) -> Result<(), Error> {
        let (reason, error) = match outcome.reason {
            Ok(reason) => (convert(reason)?, None),
            Err(error) => (v2::StopReason::Other("error".into()), Some(error)),
        };
        let usage = outcome.usage.map(convert::<v2::Usage>).transpose()?;
        let idle = v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
            v2::IdleStateUpdate::new().stop_reason(reason).usage(usage),
        ));
        if let Some(error) = error {
            // T3's alpha schema adds idle.error to the SDK's idle state.
            let mut params = encode(v2::UpdateSessionNotification::new(id, idle))?;
            params["update"]["error"] = encode(error)?;
            return self
                .cx
                .send_notification(UntypedMessage::new("session/update", params)?);
        }
        self.send(id, idle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_errors_keep_provider_status_and_redact_private_reasons() {
        use std::io::Read as _;
        let (mut log, writer) = std::io::pipe().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let public = turn_failure(
                "LLM API error 429 for url https://hidden?key=private-marker: rate-limited",
            );
            assert_eq!(
                public.message,
                "Model provider returned HTTP 429 (rate-limited)"
            );
            assert!(!public.to_string().contains("private-marker"));
            for text in [
                "LLM API error 403 for url https://private-marker: Authorization: Bearer private-marker",
                "password=private-marker",
                "\n",
                "provider at /private-marker failed",
            ] {
                let err = turn_failure(text);
                assert!(!format!("{err:?}").contains("private-marker"));
            }
            assert_eq!(turn_failure(&"x".repeat(600)).message.len(), 512);
        });
        let mut logged = String::new();
        log.read_to_string(&mut logged).unwrap();
        assert!(
            logged.contains("turn failed") && !logged.contains("private-marker"),
            "{logged}"
        );
    }

    #[test]
    fn mcp_servers_reject_malformed_entries() {
        use serde_json::json;
        for (params, v2, expected) in [
            (
                json!({"mcpServers": "not-an-array"}),
                true,
                "mcpServers must be an array",
            ),
            (
                json!({"mcpServers": [{"type":"stdio","name":"bad\n","command":"/bin/echo","args":[],"env":[]}]}),
                true,
                "Invalid MCP server name",
            ),
            (
                json!({"mcpServers": [{"type":"stdio","name":"ok","command":"/bin/echo","args":["bad\0"],"env":[]}]}),
                true,
                "Invalid MCP stdio argument",
            ),
            (
                json!({"mcpServers": [{"type":"ws","name":"ok","command":"/bin/echo","args":[],"env":[]}]}),
                false,
                "Unsupported MCP server transport",
            ),
        ] {
            let err = servers(&params, v2).expect_err("invalid mcpServers accepted");
            assert!(err.to_string().contains(expected), "{err} for {params}");
        }
    }

    #[test]
    fn git_diff_quotes_paths_and_keeps_changes_without_an_applicable_patch() {
        let diff = |path: &str, old: Option<String>, new: &str| {
            let input = v1::Diff::new(path, new).old_text(old);
            encode(tool_content(v1::ToolCallContent::Diff(input)).unwrap()).unwrap()
        };
        let path = "/work/a b\t\"c\\d";
        let created = diff(path, None, "hello\n");
        assert_eq!(created["changes"][0]["operation"], "add");
        assert_eq!(created["changes"][0]["path"], path);
        let quoted = r#""/work/a b\011\"c\\d""#;
        let patch = created["patch"]["text"].as_str().unwrap();
        assert!(
            patch.starts_with(&format!(
                "diff --git {quoted} {quoted}\n--- /dev/null\n+++ {quoted}\n"
            )),
            "{patch}"
        );
        let modified = diff("/work/note", Some("old\n".into()), "new\n");
        assert_eq!(modified["changes"][0]["operation"], "modify");
        assert!(
            modified["patch"]["text"]
                .as_str()
                .unwrap()
                .contains("-old\n+new\n")
        );
        for output in [
            diff("relative", None, "new"),
            diff("/bad\0path", None, "new"),
            diff("/same", Some("old".into()), "old"),
        ] {
            assert!(output["patch"].is_null());
            assert_eq!(output["changes"].as_array().unwrap().len(), 1);
        }
    }
}
