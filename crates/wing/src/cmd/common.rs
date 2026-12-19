//! Shared utilities for CLI subcommands.
//!
//! Provides gateway discovery, HTTP client construction, and output
//! formatting helpers used by `wing run`, `wing ps`, `wing tail`, etc.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::io::IsTerminal;
use std::ops::ControlFlow;
use std::process::ExitCode;

use anyhow::Result;
use wing_api_client::ApiClientError;
use wing_api_client::GatewayClient as GatewayApiClient;

/// Output environment for human-facing tables.
///
/// `width`: a TTY adapts to the terminal; a pipe gets [`PIPE_WIDTH`] —
/// deterministic output for `grep` / `less` / CI (terminal queries through
/// `/dev/tty` must not leak the real width into a redirect).
///
/// `color` is off unless stdout is a TTY, `NO_COLOR` is unset-or-empty (the
/// no-color.org semantics: "present and not an empty string") and the
/// terminal does not declare itself dumb.
///
/// `agent`: the command runs inside a session's shell ([`in_agent_shell`]) —
/// the reader is an agent, so tables drop the box drawing ([`render_table`]).
/// It answers "what shape", not "who": the reader's *id* is
/// [`session_id_from_env`] (which additionally validates the value), and
/// `--json` is unaffected either way: the machine surface never had a shape to
/// lose.
pub struct TableOutput {
    pub width: usize,
    pub color: bool,
    pub agent: bool,
}

/// Table width for non-TTY output: the width the hand-laid tables used to be
/// cut for, kept so pipes stay deterministic.
pub const PIPE_WIDTH: usize = 120;

impl TableOutput {
    pub fn detect() -> Self {
        let stdout_tty = std::io::stdout().is_terminal();
        Self {
            width: Self::width_for(stdout_tty),
            color: Self::color_for(
                stdout_tty,
                std::env::var_os("NO_COLOR").as_deref(),
                std::env::var_os("TERM").as_deref(),
            ),
            agent: in_agent_shell(),
        }
    }

    /// Width policy: TTY → the terminal's width (120 when the query fails);
    /// pipe → [`PIPE_WIDTH`].
    fn width_for(stdout_tty: bool) -> usize {
        if stdout_tty {
            crossterm::terminal::size().map_or(PIPE_WIDTH, |(w, _)| w as usize)
        } else {
            PIPE_WIDTH
        }
    }

    /// Colour policy (see the struct docs). Pure, so the rule is testable
    /// without a terminal.
    fn color_for(
        stdout_tty: bool,
        no_color: Option<&std::ffi::OsStr>,
        term: Option<&std::ffi::OsStr>,
    ) -> bool {
        stdout_tty
            && no_color.is_none_or(|v| v.is_empty())
            && term.is_none_or(|t| t.to_string_lossy() != "dumb")
    }
}

/// Flatten a display string to a single line: control whitespace (hard
/// newlines included) becomes a space.
///
/// Free text (session names, tool descriptions) may carry newlines; a raw one
/// breaks a tabular row in two.
pub fn single_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Render a plain table through the shared engine with the standard CLI inks
/// (dim frame, bold header), sized to `out`. Trailing newline included.
///
/// The frame is skipped when `out.agent` is set: a session's shell reads the
/// values, not the box drawing (see [`TableOutput`]).
pub fn render_table(
    table: &crate::render::table::plain::PlainTable,
    palette: &crate::config::ThemePalette,
    out: &TableOutput,
) -> String {
    use ratatui::style::Style;

    let opts = crate::render::table::plain::PlainOpts {
        width: out.width,
        color: out.color,
        framed: !out.agent,
        frame: Style::new().fg(palette.dim),
        header: Style::new().fg(palette.text).bold(),
    };
    let mut rendered = crate::render::table::plain::render(table, &opts).join("\n");
    rendered.push('\n');
    rendered
}

/// Format a configured host and port for an HTTP or WebSocket authority.
pub fn format_host_port(host: &str, port: u16) -> String {
    let host = unbracket_host(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Return the host spelling accepted by the gateway's `-H` argument.
pub fn unbracket_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

/// Format the gateway WebSocket diagnostic URL.
pub fn gateway_ws_url(host: &str, port: u16) -> String {
    format!("ws://{}/ws", format_host_port(host, port))
}

/// Ensure the gateway is running, returning `(host, port)`.
///
/// Checks the health endpoint first and starts the gateway if needed.
pub async fn ensure_gateway() -> Result<(String, u16)> {
    let config = super::backend_config::read_backend_gateway_config();
    let http_base = format!("http://{}", format_host_port(&config.host, config.port));
    let already_running = match GatewayApiClient::new(&http_base, None) {
        Ok(client) => matches!(client.health().await, Ok(h) if h.service == "wing-gateway"),
        Err(_) => false,
    };
    if !already_running {
        super::start::start_gateway(&config.host, config.port).await?;
    }
    Ok((config.host, config.port))
}

pub(crate) struct HeadlessGateway {
    pub http: GatewayApiClient,
    pub ws_url: String,
    pub api_key: Option<String>,
}

pub(crate) async fn prepare_headless_gateway(
    host: &str,
    port: u16,
    http_error: impl FnOnce(ApiClientError) -> anyhow::Error,
) -> Result<ControlFlow<ExitCode, HeadlessGateway>> {
    let http_base = format!("http://{}", format_host_port(host, port));
    let api_key = load_api_key();
    let http = GatewayApiClient::new(&http_base, api_key.as_deref()).map_err(http_error)?;

    // Setup mode rejects WebSocket handshakes, so obtain its diagnostics over HTTP first.
    if let Some(code) = super::setup::preflight_or_report(&http, &http_base).await {
        return Ok(ControlFlow::Break(code));
    }
    Ok(ControlFlow::Continue(HeadlessGateway {
        http,
        ws_url: gateway_ws_url(host, port),
        api_key,
    }))
}

/// Load the API key from TUI config (if any).
pub fn load_api_key() -> Option<String> {
    crate::config::AppConfig::load()
        .api_key
        .filter(|k| !k.is_empty())
}

/// Create a `GatewayApiClient` connected to the running gateway.
///
/// Loads the API key from TUI config and constructs the HTTP client.
pub fn create_api_client(host: &str, port: u16) -> Result<GatewayApiClient> {
    let api_key = load_api_key();
    let http_base = format!("http://{}", format_host_port(host, port));
    GatewayApiClient::new(&http_base, api_key.as_deref())
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))
}

/// Keep `stop` and `restart` alive through their gateway's terminal hangup.
/// SIGINT stays available for Ctrl-C while the terminal is open. SIGPIPE
/// suppression lets an abandoned receipt keep the command's exit status.
pub fn ignore_terminal_hangup() {
    crate::util::sigpipe::ignore();
    #[cfg(unix)]
    // SAFETY: `signal(2)` only installs a disposition; nothing is dereferenced.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
}

/// Write a receipt when stdout is still available.
pub fn println_or_ignore(line: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// Print a value as JSON to stdout.
pub fn print_json<T: serde::Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: failed to serialize JSON: {e}"),
    }
}

/// Print a value as compact JSON to stdout (single line, for agent `jq` piping).
pub fn print_json_compact<T: serde::Serialize + ?Sized>(value: &T) {
    match serde_json::to_string(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: failed to serialize JSON: {e}"),
    }
}

/// Truncate a string to at most `max` characters (Unicode-safe).
/// Appends "..." if truncated. Avoids splitting multi-byte characters.
pub fn truncate_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    // Not enough room for ellipsis — just take what fits.
    if max <= 3 {
        return chars.into_iter().take(max).collect();
    }
    let keep = max - 3;
    let truncated: String = chars.into_iter().take(keep).collect();
    format!("{truncated}...")
}

/// session id 的字节上限——与后端闸门 `common.utils.SESSION_ID_MAX_BYTES` 同值。
const SESSION_ID_MAX_BYTES: usize = 128;

/// 命令是不是在某个会话的 shell 里跑的：`WING_SESSION_ID` **在场且非空**即可（值是否
/// 像一个 id 不由它判）。
///
/// 这一个问题只决定**输出形状**——读者是不是 agent（表格去边框）。谁的会话 id、值是否
/// 可用是另一个问题（[`session_id_from_env`]），两者刻意分开：形状不需要一个能用的 id，
/// 而一个坏值也不该让输出退回人类形状。两者共享一条边界：空值等于没设，所以不会出现
/// 「人类 shell 里因为 `export WING_SESSION_ID=` 静默去边框」；空白但非空的值是合法
/// 会话 id（网关放行），形状与归属一致地按 agent 对待。
pub fn in_agent_shell() -> bool {
    std::env::var_os("WING_SESSION_ID").is_some_and(|value| !value.to_string_lossy().is_empty())
}

/// The session id of the shell this command runs in (`WING_SESSION_ID`), read
/// from the environment: the Bash tool injects it into every agent shell, so a
/// CLI invocation that runs inside a session knows *which* session that is.
///
/// 每个消费面各自解释这个值，读法只有这一份：血缘（新建会话的父）、唤醒目标、
/// 发送方归属、`wing ps` 的「读者自己那一行」。值**原样**保留（不 trim——会话 id
/// 合法地可含首尾空格，trim 会让血缘与归属指向两个不同的 id）。
///
/// The env is a **soft signal**: absent (`None`) means "the user's own shell"
/// → a root session / no reader row; a malformed value is dropped with a
/// warning and never blocks anything. The hygiene gate mirrors the backend's
/// `is_valid_session_id` (a bad value would be a 400 there anyway) — this
/// side just fails earlier and leaves a trace.
pub fn session_id_from_env() -> Option<String> {
    checked_session_id(read_session_id_env())
}

/// The sender declaration for CLI sends (normal and targeted replies alike):
/// the caller's exact ID, omitted with a warning when the gateway's
/// single-line origin gate would reject it — the message itself still goes out.
pub(crate) fn plan_attribution(caller: Option<String>) -> Option<String> {
    let caller = caller?;
    if crate::protocol::attribution::origin_requires_escaping(&caller) {
        tracing::warn!(caller = ?caller, "caller ID cannot be sent as an origin on this gateway");
        return None;
    }
    Some(caller)
}

fn read_session_id_env() -> Option<String> {
    let raw = std::env::var_os("WING_SESSION_ID")?;
    match raw.into_string() {
        Ok(value) => Some(value),
        Err(raw) => {
            tracing::warn!(value = ?raw, "WING_SESSION_ID is not valid UTF-8; ignoring it");
            None
        }
    }
}

/// Check the path and ASCII control-character rules shared by gateway session IDs.
fn checked_session_id(raw: Option<String>) -> Option<String> {
    let value = raw?;
    if !value.is_empty()
        && value.len() <= SESSION_ID_MAX_BYTES
        && !value.starts_with('.')
        && !value.contains(['/', '\\'])
        && !value.contains("..")
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Some(value);
    }
    // `?value` (Debug) escapes control characters: a malformed value must not
    // be able to inject newlines into the log.
    tracing::warn!(
        value = ?value,
        "WING_SESSION_ID is not a well-formed session id; ignoring it (it is a soft signal)"
    );
    None
}

/// Log-only reconciliation for the create read-back: the caller requested a
/// parent (the env had one) but the gateway did not record it. Soft mechanism:
/// the session was still created, so this is a warning, never an error.
pub fn warn_if_parent_dropped(requested: Option<&str>, read_back: Option<&str>) {
    if requested.is_some() && read_back.is_none() {
        tracing::warn!(
            parent = ?requested,
            "gateway did not record the session's parent"
        );
    }
}

/// 请求了创建期标题却读回**缺席** → 网关没有记录它。
///
/// 判据与 `warn_if_parent_dropped` 同形：只在读回 **None** 时判丢。读回一个**不同**
/// 的值**不算**丢失——`before_session_start` hook 完全可以在创建窗口里改名（那是
/// 合法路径，不是网关吞了字段），按「不一致」判会稳定误报。
pub fn title_was_dropped(requested: Option<&str>, read_back: Option<&str>) -> bool {
    requested.is_some() && read_back.is_none()
}

/// `warn_if_parent_dropped` 的同形兄弟：读回缺席就留一条 warning。
pub fn warn_if_title_dropped(requested: Option<&str>, read_back: Option<&str>) {
    if title_was_dropped(requested, read_back) {
        tracing::warn!(
            title = ?requested,
            read_back = ?read_back,
            "gateway did not record the session title"
        );
    }
}

pub(crate) async fn add_resume_tags(
    http: &GatewayApiClient,
    session_id: &str,
    tags: &[String],
) -> Result<()> {
    if !tags.is_empty() {
        http.tag_session(session_id, Some(tags.to_vec()), None)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to tag session: {e}"))?;
    }
    Ok(())
}

/// Verify the requested tags actually landed on `session_id`.
///
/// A create whose tags were dropped would reopen the "dispatched but untagged"
/// window this feature exists to close, so the CLI reads the tags back (no ops —
/// a read, not a write) and fails loudly here, before the prompt is sent.
///
/// Returns the session's **resulting** tags (existing + newly added), which
/// callers report as the outcome.
pub async fn ensure_tags_applied(
    http: &GatewayApiClient,
    session_id: &str,
    tags: &[String],
) -> Result<Vec<String>> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let resp = http
        .tag_session(session_id, None, None)
        .await
        .map_err(|e| anyhow::anyhow!("failed to verify --tag on session {session_id}: {e}"))?;
    let missing = missing_tags(tags, &resp.tags);
    if !missing.is_empty() {
        anyhow::bail!("gateway did not apply tags {missing:?} to session {session_id}");
    }
    Ok(resp.tags)
}

/// Run a session-scoped call with the CLI's **404 → resume → retry** convention.
///
/// A 404 from a session endpoint means "not loaded **right now**" (evicted, or
/// never hydrated since the gateway started) — not "does not exist": eviction
/// only reclaims memory, the disk state is kept. Every command that reads a
/// session follows the same rule, so an operator never has to know whether a
/// session was evicted before running `wing tail|head|info|branches|fork|
/// rewind|compact|update`.
///
/// The retry happens **once**: if the resumed call 404s again, or the resume
/// itself 404s (the session is not on disk either), that error is the honest
/// answer.
///
/// `map_call_error` renders a failure of `call` itself — the first attempt when
/// it is not a 404, and the single retry. The resume failure always goes
/// through [`session_error`] (that is the "evicted ≠ missing" case, and the
/// archived hint). Commands differ only in this mapping: the control plane
/// wants `session <id>: <detail>` everywhere ([`session_failed`]), while
/// `wing tail` / `head` / `info` print the gateway error verbatim.
pub async fn hydrate_on_404<T, F, Fut, M>(
    http: &GatewayApiClient,
    session_id: &str,
    call: F,
    map_call_error: M,
) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, ApiClientError>>,
    M: Fn(ApiClientError) -> anyhow::Error,
{
    match call().await {
        Ok(value) => Ok(value),
        Err(first) if first.is_not_found() => {
            // 404 = 不在内存 ⇒ 水合一次；磁盘上也没有才算真的不存在。
            http.resume_session(session_id)
                .await
                .map_err(|e| session_error(session_id, &e))?;
            // 重试：会话此时已知在内存，再来 404 是**另一个 404**（fork / rewind
            // 的 uuid 未命中就是这一种）——网关的 detail 才是答案，交给调用方的
            // 映射原样带出，不在这里改写成"会话不存在"。
            call().await.map_err(map_call_error)
        }
        Err(e) => Err(map_call_error(e)),
    }
}

/// 连上本机网关的 HTTP client（[`ensure_gateway`] 按需拉起守护进程，再建客户端）。
///
/// 编排子命令的开场白。不在这里返回端点：`wait` / `asks` 要自己拼 `ws://host:port/ws`，
/// `reload` 要在拉起前后各探活一次（`was_running`），三者仍分开取端点——端点解析只有
/// 一份，两条路都走 [`ensure_gateway`]。
pub async fn connect() -> Result<GatewayApiClient> {
    let (host, port) = ensure_gateway().await?;
    create_api_client(&host, port)
}

/// 一条子命令失败的统一出口：`wing <cmd> error: <e>` + 退出码 1。
///
/// `cmd` 是用户敲的那个名字（`ps` / `info` / `interrupt` / `compact` …）——与
/// clap 的子命令名一致，`wing <cmd> error:` 是各命令既有的文案形状。
pub fn fail(cmd: &str, error: impl std::fmt::Display) -> ExitCode {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "wing {cmd} error: {error}");
    ExitCode::FAILURE
}

/// `session <id>: <gateway error>` — status code and detail verbatim.
pub fn session_failed(session_id: &str, error: &ApiClientError) -> anyhow::Error {
    anyhow::anyhow!("session {session_id}: {error}")
}

/// One friendly line for a session-scoped API failure.
///
/// 404 gets the "evicted ≠ missing" wording (with the way out: `wing resume`
/// or `wing ps --all`) — except an **archived** 404 (tagged
/// `error="session_archived"`): there the way out is `wing archive
/// --restore`. 409 passes through the gateway's own reason (busy /
/// subscribed / not durable) — the status code and the reason are the useful
/// part, so both stay in the message. Everything else keeps the transport
/// error verbatim (never re-classify a network failure as "not found").
pub fn session_error(session_id: &str, error: &ApiClientError) -> anyhow::Error {
    if error.is_session_archived() {
        anyhow::anyhow!(
            "session {session_id} is archived — restore it with \
             `wing archive --restore {session_id}` \
             (`wing archive --list` shows the archive)"
        )
    } else if error.is_not_found() {
        anyhow::anyhow!(
            "session {session_id} not found (not loaded and not on disk); \
             `wing ps --all` lists every known session"
        )
    } else {
        session_failed(session_id, error)
    }
}

/// Requested tags not present in `actual` (pure; unit-tested).
fn missing_tags<'a>(requested: &'a [String], actual: &[String]) -> Vec<&'a str> {
    requested
        .iter()
        .filter(|tag| !actual.iter().any(|applied| applied == *tag))
        .map(String::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_preserves_the_callers_exact_id() {
        for caller in ["parent-1", " parent-1 ", " ", "会话-🧪"] {
            let origin = plan_attribution(Some(caller.into()));
            assert_eq!(origin.as_deref(), Some(caller));
        }
    }

    #[test]
    fn attribution_follows_the_gateway_single_line_rule() {
        for caller in ["a\u{200d}b", "a\u{2028}b", "a\u{2029}b", "a\u{85}b"] {
            assert_eq!(plan_attribution(Some(caller.into())), None);
        }
        assert_eq!(plan_attribution(None), None);
    }

    #[test]
    fn missing_tags_reports_only_absent() {
        let requested = vec!["executor".to_string(), "task=x".to_string()];
        let actual = vec!["task=x".to_string(), "favorite".to_string()];
        assert_eq!(missing_tags(&requested, &actual), vec!["executor"]);
        assert!(missing_tags(&requested, &requested).is_empty());
        assert_eq!(missing_tags(&requested, &[]).len(), 2);
    }

    /// 合法 env 值原样带上；缺席（`None`）静默——两类合法形态。
    /// 卫生判据与后端闸门同口径：只防穿越与卫生，不限定 id 形态。
    #[test]
    fn a_well_formed_caller_passes_through_verbatim() {
        for ok in [
            "20261015-211837-87e3fac2",
            "team-A_1.2", // 内部点、任意 Unicode 都放行（只防穿越与卫生）
            "会话-一",
            "  sched  ", // 首尾空格是合法 id 的一部分：原样保留
            " ",
            &"x".repeat(SESSION_ID_MAX_BYTES), // 上限本身是合法值（字节）
        ] {
            assert_eq!(
                checked_session_id(Some(ok.to_string())).as_deref(),
                Some(ok),
                "{ok:?} should pass"
            );
        }
        assert_eq!(checked_session_id(None), None, "absent is silent");
    }

    /// 控制字符（含首尾 tab / 换行）整条拒绝并留 warn——与后端闸门同口径。
    #[test]
    fn control_characters_reject_the_whole_value() {
        assert_eq!(checked_session_id(Some("\t sched\n".to_string())), None);
        assert_eq!(checked_session_id(Some("sch\ted".to_string())), None);
    }

    #[test]
    fn malformed_parent_values_are_dropped() {
        let too_long = "x".repeat(SESSION_ID_MAX_BYTES + 1);
        for bad in [
            "",        // 空串
            ".hidden", // 点开头（存储的点命名空间）
            "a/b",     // 路径分隔符
            "a\\b",    // Windows 分隔符也防（id 是单层路径组件）
            "a..b",    // 父目录引用
            "..",
            "line\nbreak", // 控制字符（也防日志注入）
            "tab\there",
            "del\u{7f}",
            too_long.as_str(),
        ] {
            assert_eq!(
                checked_session_id(Some(bad.to_string())),
                None,
                "{bad:?} must be dropped"
            );
        }
    }

    /// 形状判据的边界：空值等于没设；空白但非空是合法会话 id，
    /// 形状与归属一致地按 agent 对待。
    #[test]
    fn only_an_empty_session_id_counts_as_a_human_shell() {
        use std::ffi::OsStr;
        let counts =
            |value: Option<&OsStr>| value.is_some_and(|value| !value.to_string_lossy().is_empty());
        assert!(!counts(None));
        assert!(!counts(Some(OsStr::new(""))));
        assert!(counts(Some(OsStr::new("   "))));
        assert!(counts(Some(OsStr::new("20261015-211837-87e3fac2"))));
        assert!(
            counts(Some(OsStr::new("  sched  "))),
            "非空就够，好坏归身份闸门"
        );
    }

    /// 读回校验只在**确实请求了标题**且读回**缺席**时判"丢"。
    #[test]
    fn a_title_only_counts_as_dropped_when_it_was_requested_and_absent() {
        assert!(title_was_dropped(Some("p-46"), None));
        assert!(!title_was_dropped(Some("p-46"), Some("p-46")));
        // 读回一个**不同**的值不是丢失：创建 hook 可以在窗口里改名（合法路径），
        // 按"不一致"判会稳定误报。
        assert!(!title_was_dropped(Some("p-46"), Some("hook 起的名字")));
        // 没请求标题：读回什么都正常（自动标题 / 既有名字 / 空）。
        assert!(!title_was_dropped(None, None));
        assert!(!title_was_dropped(None, Some("auto title")));

        // 两条 warn 路径都要真的走一遍（读回缺席 / 没丢）。装一个默认 subscriber：
        // 没有 subscriber 时 tracing 的 callsite 不启用，宏体一行都不会执行。
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry());
        warn_if_title_dropped(Some("p-46"), None);
        warn_if_title_dropped(Some("p-46"), Some("p-46"));
    }

    #[test]
    fn single_line_flattens_control_whitespace() {
        // 硬换行 / tab / CR 都是行结构，进表格前必须压成空格。
        assert_eq!(single_line("first\nsecond"), "first second");
        assert_eq!(single_line("a\tb\rc"), "a b c");
        // 普通文本原样（不折叠已有空格）。
        assert_eq!(single_line("keep  the  spaces"), "keep  the  spaces");
    }

    #[test]
    fn host_port_format_keeps_ipv4_and_brackets_ipv6() {
        assert_eq!(format_host_port("127.0.0.1", 32523), "127.0.0.1:32523");
        assert_eq!(format_host_port("::1", 32523), "[::1]:32523");
        assert_eq!(format_host_port("[::1]", 32523), "[::1]:32523");
        assert_eq!(gateway_ws_url("::1", 32523), "ws://[::1]:32523/ws");
        assert_eq!(unbracket_host("[::1]"), "::1");
    }

    #[test]
    fn table_output_policy_is_testable_without_a_terminal() {
        use std::ffi::OsStr;
        // 管道：固定宽度（确定性）、永不着色。
        assert_eq!(TableOutput::width_for(false), PIPE_WIDTH);
        assert!(!TableOutput::color_for(false, None, None));
        // TTY：默认着色；NO_COLOR 非空即退出（空串不算 opt-out，no-color.org 口径）。
        assert!(TableOutput::color_for(true, None, None));
        assert!(!TableOutput::color_for(true, Some(OsStr::new("1")), None));
        assert!(TableOutput::color_for(true, Some(OsStr::new("")), None));
        // TERM=dumb 同样退出。
        assert!(!TableOutput::color_for(
            true,
            None,
            Some(OsStr::new("dumb"))
        ));
        assert!(TableOutput::color_for(
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
    }
}
