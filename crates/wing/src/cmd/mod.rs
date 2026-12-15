//! CLI subcommands and dispatch.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::app::run_app;
use crate::app::transport::Transport;
use crate::config::AppConfig;
use crate::gateway::GatewayClient;
use crate::tui;
use crate::util::logging::init_logging;
use wing_api_client::GatewayClient as GatewayApiClient;

pub mod archive;
pub mod args;
pub mod argv;
pub mod asks;
pub(crate) mod backend_config;
pub mod branch;
pub mod cache;
pub mod common;
pub mod config;
pub mod control;
mod discover;
mod exit_summary;
pub mod find;
pub mod lifecycle;
pub mod messages;
pub mod ps;
pub mod query;
mod release;
pub mod reload;
mod restart;
pub mod run;
mod settings_api;
pub(crate) mod setup;
pub(crate) mod start;
mod status;
mod stop;
pub mod tag;
pub mod usage;
pub mod wait;
pub mod wake;
mod wake_common;
pub mod watch;

/// wing — AI agent CLI
#[derive(Parser, Debug)]
#[command(
    version,
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        " (", env!("WING_COMMIT_HASH"), ") ",
        "built ", env!("WING_BUILD_TIME"), " ",
        "[", env!("WING_TARGET"), "]",
    ),
    about,
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    // ---- stdio mode arguments ----
    /// Prompt text (triggers stdio mode).
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Override model id (references `providers[].models` in the gateway config).
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Override tools (comma-separated). If not set, uses template defaults.
    #[arg(long = "tools")]
    pub tools: Option<String>,

    /// Agent to use for the session (name from `wing agents`; default: the
    /// gateway's default agent).
    ///
    /// stdio mode only (`wing -p ... --agent executor`); with a subcommand put
    /// it after the subcommand, e.g. `wing run --agent executor ...`.
    #[arg(long = "agent")]
    pub agent: Option<String>,

    /// Attach tags to the session (stdio mode `wing -p` only — subcommands
    /// like `wing run` / `wing tag` carry their own `--tag`; a misplaced
    /// top-level flag is rejected instead of being silently dropped).
    #[arg(long = "tag", value_delimiter = ',')]
    pub tag: Vec<String>,

    /// Resume an existing session by ID.
    #[arg(short = 'r', long = "resume")]
    pub resume: Option<String>,

    /// Create (or adopt) a session with this ID — create-or-adopt.
    ///
    /// When the ID does not exist yet the new session gets exactly this ID
    /// (orchestrators generate their own UUIDs); when it already exists the
    /// existing session is adopted (resume semantics, with the CLI overrides
    /// applied as the resume subset). Mutually exclusive with `-r/--resume`.
    #[arg(long = "session-id")]
    pub session_id: Option<String>,

    /// NOT SUPPORTED — always rejected (wing cannot truncate a session).
    ///
    /// An orchestrator's "resume the session at an earlier point" flag. wing has
    /// no history-truncation support, and silently ignoring it would let an
    /// orchestrator believe its context was rolled back while wing kept the full
    /// history. Passing it exits non-zero with an explicit message.
    #[arg(long = "resume-session-at")]
    pub resume_session_at: Option<String>,

    /// Replace system prompt.
    #[arg(long = "system-prompt")]
    pub system_prompt: Option<String>,

    /// Append to system prompt.
    #[arg(long = "append-system-prompt")]
    pub append_system_prompt: Option<String>,

    /// Maximum agent loop turns.
    #[arg(long = "max-turns")]
    pub max_turns: Option<u32>,

    /// Reasoning effort level.
    #[arg(long = "effort")]
    pub effort: Option<String>,

    /// Answer a pending Ask by its tool_call_id (stdio mode).
    ///
    /// Routes the prompt to that ask's feedback waiter instead of the session
    /// inbox; find the id with `wing asks <sid>`. (`wing run` carries the same
    /// flag on the subcommand; this top-level copy exists so the stdio argument
    /// filter keeps it — see `filter_unknown_args`.)
    #[arg(long = "tool-call-id")]
    pub tool_call_id: Option<String>,

    /// Output format: text (default), json, stream-json.
    #[arg(long = "output-format", default_value = "text")]
    pub output_format: String,
    /// Input format: text (default), stream-json.
    #[arg(long = "input-format", default_value = "text")]
    pub input_format: String,

    /// Emit `stream_event` frames (Anthropic SSE shape) for token-level streaming.
    ///
    /// The NDJSON stdio protocol's `--include-partial-messages` flag. stdio mode
    /// only, and only with `--output-format stream-json` (text/json have no
    /// NDJSON channel to carry the frames — the flag is then a no-op with a log
    /// warning). Without the flag the output is byte-identical to before.
    #[arg(long = "include-partial-messages")]
    pub include_partial_messages: bool,

    /// Skip dangerous command review (YOLO mode).
    #[arg(long = "yolo")]
    pub yolo: bool,

    // ---- global output flag (available to every subcommand) ----
    /// Output JSON (for agent consumption). Default is table/text.
    #[arg(global = true, long = "json")]
    pub json: bool,
}

impl Cli {
    /// Check if this CLI invocation triggers stdio mode.
    ///
    /// The post-parse half of the pair; `stdio::is_stdio_mode()` scans the raw
    /// argv for the same two triggers. See that function's doc comment for the
    /// contract.
    pub fn is_stdio_mode(&self) -> bool {
        self.prompt.is_some() || self.input_format == crate::stdio::STDIO_INPUT_FORMAT
    }
}

/// Available subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Launch the TUI frontend (default when no subcommand given).
    Tui {
        /// Gateway host (default: from backend config).
        #[arg(long)]
        host: Option<String>,

        /// Gateway port (default: from backend config).
        #[arg(long)]
        port: Option<u16>,

        /// Dump the *current* TUI config file as canonical (commented) YAML to stdout and exit.
        ///
        /// Reads `$WING_HOME/tui/config.yaml` (a broken file is reported on stderr instead of
        /// being dumped as defaults). Secret leaves are MASKED by default: `api_key` becomes
        /// `null` plus a `# 已掩码（•••••••• 1234）` comment — pass --show-secrets for the real
        /// values.
        #[arg(long)]
        dump_config: bool,

        /// Write secret values (`api_key`) verbatim instead of masking them (--dump-config only).
        ///
        /// WARNING: stdout then carries the real secret. Use it for the round-trip
        /// (`wing tui --dump-config --show-secrets > config.yaml`) and be aware that anything
        /// capturing stdout — a redirected file, a log, CI output — now holds your key.
        #[arg(long = "show-secrets")]
        show_secrets: bool,
    },

    /// Start the gateway daemon in the background.
    Start {
        /// Gateway host (default: from config).
        #[arg(long)]
        host: Option<String>,

        /// Gateway port (default: from config).
        #[arg(long)]
        port: Option<u16>,
    },

    /// Stop the gateway daemon.
    Stop,

    /// Restart the gateway daemon (stop + start; safe when it is not running).
    Restart {
        /// Gateway host (default: from config).
        #[arg(long)]
        host: Option<String>,

        /// Gateway port (default: from config).
        #[arg(long)]
        port: Option<u16>,
    },

    /// Show gateway daemon status.
    Status,

    /// Launch a task in the background (non-blocking).
    ///
    /// Creates a session, sends the prompt, and returns immediately
    /// with the session ID. Use `wing wait` to block until completion.
    Run(args::RunArgs),

    /// Block until specified sessions finish.
    ///
    /// Accepts multiple session IDs. Polls session status via HTTP
    /// and listens for TurnResult events via WebSocket. Returns when
    /// all sessions reach a terminal state (idle/inactive).
    Wait {
        /// Session IDs to wait for (space-separated).
        session_ids: Vec<String>,
        /// Maximum wait time in seconds (default 600).
        #[arg(long, default_value = "600")]
        timeout: u64,
    },

    /// List sessions: one row per task plus one row per active sub-agent.
    ///
    /// The human default lists **tasks** — level 0 of the lineage, one row
    /// each, descendants counted in a `SUB` column (`40 ?1 ●3` = sub-agents /
    /// of them waiting for you / of them working; the count includes the ones
    /// that also get their own row) — **and** one row per active sub-agent
    /// (`working` / `waiting`, at any depth): what is running never hides
    /// behind a fold. A task stays in that view while any of its descendants is
    /// still around, so the inactive filter never cuts a subtree off from the
    /// task that spawned it. Sub rows carry a `↳` before their id.
    ///
    /// Row order answers the reader's questions in turn: yourself (only inside
    /// a session's shell, marked `->you`), the active sessions in your subtree,
    /// every other active session, pinned, idle. In a session's shell the table
    /// is printed without a frame. Expand with `--parent <sid>` (that task's
    /// sub-agents, one level down) or `--tree` (the whole forest, every status);
    /// `--tag` and `--parent` narrow the row set and therefore carry neither
    /// the SUB column nor the footer (see those flags).
    Ps {
        /// Show all sessions including inactive ones.
        ///
        /// In the default (task) view this widens which tasks appear — rows
        /// stay folded into their task, and sub-agents are listed only while
        /// active. Pinned sessions are shown even without this flag (pin means
        /// "keep this one in sight"): they rank after every active row but
        /// before the idle ones — only `--json` floats them to the top.
        #[arg(long = "all")]
        all: bool,
        /// Filter by tag (repeatable / comma-separated; multiple tags = AND).
        ///
        /// A tag match is a row of its own (any depth, not folded into a
        /// task: tags cut across the lineage). Implies --all: tags describe
        /// long-term taxonomy (favorites / task subs are often inactive),
        /// so inactive matches are included. The narrowed row set carries no
        /// SUB column: a per-row rollup would count descendants that are not
        /// on screen (a tagged task and its tagged child would count the same
        /// grandchild twice) — same rule as the missing footer. Use --tree for
        /// structure.
        #[arg(long = "tag", value_delimiter = ',')]
        tag: Vec<String>,
        /// List the sessions created by SESSION_ID (its direct children).
        ///
        /// Lineage in one question: "who did I spawn?" — one level down, one
        /// row per child. Implies --all — lineage is a long-term fact (same
        /// rationale as --tag): a scheduler's subs are usually idle or
        /// inactive by the time you look. No SUB column here either: these
        /// rows are the subs, and their rollups would count grandchildren
        /// outside this layer (a gateway that answers ?parent= with direct
        /// children only has nothing to count anyway). Drill one level down
        /// per child, or use --tree.
        #[arg(long = "parent", value_name = "SESSION_ID")]
        parent: Option<String>,
        /// Draw the lineage forest: children nest under the session that
        /// created them (├─ / └─ prefixes), pinned roots float with their
        /// whole subtree.
        ///
        /// Filters keep the same rule as everywhere else: a session whose
        /// creator is not in the listed set renders as a root (so
        /// `--parent X --tree` shows X's children at depth 0). Human table
        /// only: with --json the machine surface stays the flat list.
        #[arg(long = "tree")]
        tree: bool,
        /// Redraw every 2 seconds (clear screen + reprint).
        ///
        /// A display mode, not a stream: each redraw repeats the whole table, so
        /// piping it somewhere that reads to the end (`> file`, `| cat`) sees the
        /// frames concatenated.
        #[arg(short = 'w', long = "watch")]
        watch: bool,
    },

    /// Show session runtime info (model, tools, tokens, status).
    Info {
        /// Session ID.
        session_id: String,
    },

    /// Show a session's KV prefix-cache ledger: theory vs actual hit rate, and which
    /// call broke the prefix (with who to blame).
    ///
    /// The human view lists **forks only** — one row per call that could not continue
    /// the previous prefix, with the segment label that diverged, the blame
    /// (external / tools / composition / compact / provider), whether you could have
    /// avoided it, and the estimated tokens lost. Clean calls (cold / hit /
    /// block-granularity delivery) never appear: there is nothing to act on.
    ///
    /// Without a SESSION_ID the most recently active session is read, and the resolved
    /// id is printed in the header (the command never silently picks one).
    Cache {
        /// Session ID (omit to read the most recently active session).
        session_id: Option<String>,
        /// How many forks / calls to read (1..=200; default 20).
        #[arg(long, value_name = "N", default_value_t = cache::DEFAULT_LIMIT)]
        limit: u32,
        /// Expand one fork: its row ordinal as shown in the table (1 = newest) or
        /// its timestamp (copy the WHEN column).
        #[arg(long, value_name = "TS|INDEX")]
        why: Option<String>,
    },

    /// Your own usage history: activity heatmap, tokens, sessions, sub-agents.
    ///
    /// Default view is a dashboard (heatmap + today + "me vs my agents" + models);
    /// `--by <dim>` prints one ranked breakdown instead. Every number comes from
    /// the audit flow in `wing.db`; the dashboard says where that flow starts
    /// when it is younger than the window.
    Usage {
        /// Range start: all | today | yesterday | <N>d|<N>w|<N>m|<N>y | 2026-10-01
        /// (m = 30 days, y = 365 days; relative forms count back from today).
        #[arg(long, value_name = "WHEN", default_value = "12w")]
        since: String,
        /// Range end, inclusive (same forms as --since, except `all`).
        #[arg(long, value_name = "WHEN", default_value = "today")]
        until: String,
        /// Breakdown dimension: day | model | session | tool | workspace | agent | origin.
        #[arg(long, value_name = "DIM")]
        by: Option<String>,
        /// Heatmap metric: tokens | messages | human-messages | calls | tools | sessions
        /// (dashboard only; human-messages counts inputs explicitly sent by a human).
        #[arg(long, value_name = "METRIC", default_value = "tokens")]
        metric: String,
        /// Scope every number to this session (and, with --tree, its descendants).
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Include descendant sessions (requires --session).
        #[arg(long)]
        tree: bool,
        /// Rows for a ranked breakdown (1..=200; default 20).
        #[arg(long, value_name = "N", default_value_t = usage::DEFAULT_LIMIT)]
        limit: u32,
        /// Redraw every 2 seconds (clear screen + reprint).
        ///
        /// A display mode, not a stream — same shape as `wing ps -w`.
        #[arg(short = 'w', long = "watch")]
        watch: bool,
    },

    /// Interrupt the session's current task (the TUI's Esc).
    #[command(visible_alias = "int")]
    Interrupt {
        /// Session ID.
        session_id: String,
    },

    /// Fork a session at a message node — the new session keeps the prefix.
    ///
    /// The node's own text is returned as `draft` (it is left out of the new
    /// session so it can be re-sent, edited). Get uuids from `wing branches`;
    /// `--at current` copies the whole chain.
    Fork {
        /// Session ID.
        session_id: String,
        /// Target message uuid (`current` = the latest state).
        #[arg(long, value_name = "UUID")]
        at: String,
    },

    /// Rewind a session to just before a message node.
    ///
    /// The cut message comes back as `draft` for re-sending. Get uuids from
    /// `wing branches`; `--to current` is a no-op (already the latest state).
    Rewind {
        /// Session ID.
        session_id: String,
        /// Target message uuid (`current` = no-op).
        #[arg(long, value_name = "UUID")]
        to: String,
    },

    /// List a session's forkable / rewindable message nodes (the uuids `fork` / `rewind` take).
    Branches {
        /// Session ID.
        session_id: String,
    },

    /// Show a session's pending Ask question(s) — with the tool_call_id to answer them.
    ///
    /// A pending ask's tool call is not on the chain yet, so `wing tail` cannot
    /// see it; this reads the live session snapshot (read-only, one shot).
    Asks {
        /// Session ID.
        session_id: String,
        /// Block up to N seconds for an ask to appear (default: report the
        /// current snapshot only).
        #[arg(long, default_value = "0")]
        wait: u64,
    },

    /// Compact a session's context (manual compaction).
    Compact {
        /// Session ID.
        session_id: String,
        /// Optional compaction focus, appended to the compact prompt (without
        /// it the default strategy runs).
        instruction: Option<String>,
    },

    /// Update session state — only the fields you pass are sent.
    ///
    /// One exception to read before scripting: `--agent` switches the
    /// template, and the new template's thinking / effort / yolo values come
    /// with it (the gateway rebuilds the agent); the command reports that.
    Update(control::UpdateArgs),

    /// Hot-reload the gateway configuration (config / hooks / commands /
    /// providers / skills & rules / log level; per-item results, in order).
    Reload,

    /// Create an empty session and print its id.
    ///
    /// File-backed sessions are persisted immediately, so their ids can be
    /// resumed after the gateway restarts.
    New(lifecycle::NewArgs),

    /// Load an evicted session back into gateway memory and print its state.
    Resume {
        /// Session ID.
        session_id: String,
    },

    /// Read or edit session tags (also: --list for the global inventory).
    ///
    /// Tags are opaque strings (lowercase recommended; `k=v` is a namespace
    /// convention). Positional args add tags, --remove removes them; both in
    /// one call is applied atomically. Idempotent; never wakes evicted
    /// sessions; no tags at all = pure read. File-backed sessions save tag
    /// changes immediately, including on an empty session.
    Tag {
        /// Session ID (omit when using --list).
        session_id: Option<String>,
        /// Tags to add (repeatable / comma-separated).
        #[arg(value_delimiter = ',')]
        tags: Vec<String>,
        /// Tags to remove (repeatable / comma-separated).
        #[arg(long = "remove", value_delimiter = ',')]
        remove: Vec<String>,
        /// List all tags across sessions with counts (inactive included).
        #[arg(long = "list")]
        list: bool,
    },

    /// Evict sessions from gateway memory (idle ones only; disk state is kept).
    ///
    /// Releases the in-memory state (worker + provider clients) of idle
    /// sessions immediately, without waiting for the idle TTL. Busy sessions
    /// (working / waiting or with pending input), subscribed ones, and
    /// non-durable backends are refused with 409.
    Release {
        /// Session IDs to release (space-separated).
        session_ids: Vec<String>,
    },

    /// Find sessions by content: one row per matching session, with the snippet
    /// that matched.
    ///
    /// Scans the **live** sessions' history — the file backend's `history.jsonl`
    /// **raw bytes** plus the in-memory backend's records (no index, no archive):
    /// 260 live sessions / 203 MB takes ~0.2 s. The query is a literal
    /// substring, ASCII case-insensitive — a regex is not a search here (that is
    /// what `Grep` is for). The match is on the raw line, so JSON **key names**
    /// and tool payloads count as hits too, not just message text.
    ///
    /// Each row is one session, newest matching record first: the session id
    /// (paste it into `wing tail` / `wing resume`), the runtime status, when the
    /// newest matching record was written, its role, how many records matched, the
    /// session name and a ±40-character snippet. **The snippet is what tells
    /// sessions apart** — the name is the first user text truncated at 100
    /// characters, and 44% of sessions share theirs with someone else.
    ///
    /// The footer states how many live sessions were searched; archived sessions
    /// are **not** included. A scan stopped at the match cap, a row set cut by
    /// `--limit`, lines skipped over the line-size cap and unreadable sessions each
    /// get their own line (never silently fewer rows).
    Find {
        /// Literal substring to search for (ASCII case-insensitive).
        query: String,
        /// Maximum number of session rows (1..=50; default 20).
        #[arg(long, value_name = "N", default_value_t = find::DEFAULT_LIMIT)]
        limit: u32,
        /// Search only this one session instead of every live session.
        ///
        /// The gateway resolves it on **disk**: a session that was evicted (not
        /// in gateway memory) is still searchable as long as its history is
        /// there; one without live history is a 404.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
    },

    /// Archive sessions (cold storage), restore them, or list the archive.
    ///
    /// `wing archive <ids>` moves sessions into the gateway's archive: they
    /// disappear from `wing ps` and any command addressing them reports
    /// "archived" with a restore hint. `--restore <ids>` moves them back
    /// (restore lives under the same subcommand on purpose — no `unarchive`
    /// sibling); `--list` shows the archive (a gateway-side index read, no
    /// session-directory scan). Archiving is a pure move: session bytes are
    /// untouched. Restoring refreshes the session's age (an explicit restore
    /// is an interest signal — the auto-archive sweep must not immediately
    /// re-archive it).
    ///
    /// The gateway refuses busy / subscribed / non-archivable-backend
    /// sessions with 409 (same pinning rules as `wing release`).
    Archive {
        /// Session IDs to archive / restore (space-separated).
        session_ids: Vec<String>,
        /// Restore archived sessions instead of archiving.
        #[arg(long)]
        restore: bool,
        /// List archived sessions (cannot be combined with IDs / --restore).
        #[arg(long)]
        list: bool,
    },

    /// Wake me when a session settles or asks a question (register / list / cancel).
    ///
    /// `wing watch <SID>` subscribes to that session: when it settles (it will not
    /// run again on its own — see below) or asks a question, MY session receives
    /// one ordinary user message — the built-in envelope carries the subtype, turn
    /// count, duration and the last reply (or the question plus the `tool_call_id`
    /// to answer with). It is the non-blocking alternative to `wing wait`.
    ///
    /// A `done` is held while that session still has work of its own: as long as
    /// sessions it spawned are running (or are themselves owed a wake-up) the
    /// completion does not fire — it fires on the first settle instead.
    /// Questions are never held, and never consume the quota.
    ///
    /// The target defaults to `WING_SESSION_ID` (present in an agent's shell);
    /// outside one, pass `--to <sid>`. One `done` delivery consumes one unit of
    /// the quota (default 1 — the trigger then finishes); `ask` deliveries never
    /// do. Archiving the source or target cancels the trigger.
    Watch(watch::WatchArgs),

    /// Schedule a wake-up (heartbeat): deliver a message at `--in/--at/--every/--daily`.
    ///
    /// ```sh
    /// wing wake --in 30m -p "check the build"
    /// wing wake --every 30m -p "poll the queue"
    /// wing wake --daily 07:00 --times 7 -p "morning triage"
    /// ```
    ///
    /// `--times` only applies to the recurring specs (`--every` / `--daily`).
    /// The target defaults to `WING_SESSION_ID`; outside one, pass `--to <sid>`.
    Wake(wake::WakeArgs),

    /// Read and change the gateway configuration (Setting API).
    ///
    /// Works while the gateway is degraded (setup mode), which is exactly when
    /// the TUI panel is unreachable. Never auto-starts the gateway.
    Config {
        #[command(subcommand)]
        command: config::ConfigCommand,
    },

    /// Show last N messages from a session (like `tail`).
    Tail {
        /// Session ID.
        session_id: String,
        /// Number of messages to show (default 10).
        #[arg(short = 'n', long, default_value = "10")]
        n: usize,
        #[arg(
            short = 't',
            long,
            default_value = "all",
            value_delimiter = ',',
            help = messages::FILTER_HELP
        )]
        filter: Vec<messages::FilterArg>,
    },

    /// Show first N messages from a session (like `head`).
    Head {
        /// Session ID.
        session_id: String,
        /// Number of messages to show (default 10).
        #[arg(short = 'n', long, default_value = "10")]
        n: usize,
        #[arg(
            short = 't',
            long,
            default_value = "all",
            value_delimiter = ',',
            help = messages::FILTER_HELP
        )]
        filter: Vec<messages::FilterArg>,
    },

    /// List available models (grouped by provider).
    Models,

    /// List available tools.
    Tools,

    /// List available agent templates.
    Agents,

    /// Serve ACP (Agent Client Protocol) on stdio — for ACP clients (editors,
    /// agent orchestrators). Bridges every ACP session to a local wing session.
    Acp {
        /// Agent template for new sessions (default: gateway default template).
        #[arg(long)]
        agent: Option<String>,

        /// Initial model override for new sessions (clients can change it later).
        #[arg(long)]
        model: Option<String>,
    },
}

/// Error message when the top-level `--tag` is used outside stdio mode.
///
/// Stdio mode (`wing -p --tag ...`) consumes it legitimately; every other
/// path would silently drop it (clap accepts the flag before the subcommand
/// but nothing reads it), which recreates the "dispatched but untagged" gap.
/// `None` = invocation is fine.
fn misplaced_global_tag_error(tags: &[String]) -> Option<String> {
    if tags.is_empty() {
        return None;
    }
    Some(
        "top-level --tag only applies to stdio mode (wing -p --tag ...); with a \
         subcommand put it after the subcommand, e.g. `wing run --tag executor ...`"
            .to_string(),
    )
}

/// Error message when the top-level `--session-id` is used outside stdio mode.
///
/// Stdio mode (`wing -p --session-id ...`) is the only consumer. The flag must be
/// part of the clap definition (otherwise the stdio argument filter would silently
/// drop it), which means a misplaced use now parses fine and would reach dispatch
/// with nobody reading it — the "silently ignored" shape we refuse. Refuse with a
/// pointer instead: exit 1 + this message. (Before the flag
/// existed clap rejected it as an unknown argument — also exit ≠ 0, just with no
/// explanation of the stdio-only intent.)
/// `None` = invocation is fine.
fn misplaced_session_id_error(session_id: Option<&str>) -> Option<String> {
    let session_id = session_id?;
    Some(format!(
        "top-level --session-id only applies to stdio mode (wing -p --session-id {session_id} ...); \
         wing refuses it here instead of ignoring it. On other paths the session id is \
         backend-generated (wing run) or positional (wing info/tail/head/release)."
    ))
}

/// Error message when the top-level `--include-partial-messages` is used outside
/// stdio mode.
///
/// Same reasoning as the `--session-id` / `--tag` guards: the flag must live on
/// the top-level `Cli` (otherwise the stdio argument filter would silently drop
/// it — the exact failure this feature removes), which means clap accepts it
/// next to subcommands where nobody reads it. Refuse with a pointer instead of
/// silently ignoring. `None` = invocation is fine.
fn misplaced_include_partial_messages_error(flag: bool) -> Option<String> {
    if !flag {
        return None;
    }
    Some(
        "top-level --include-partial-messages only applies to stdio mode \
         (wing -p ... --output-format stream-json); wing refuses it here instead of \
         silently ignoring it."
            .to_string(),
    )
}

/// Error message when the top-level `--tool-call-id` is used outside stdio mode.
///
/// Stdio mode (`wing -p ... --tool-call-id ...`) is one consumer; the other is
/// `wing run`'s own `--tool-call-id` (placed **after** the subcommand, where it
/// binds to `RunArgs`). The flag must live on the top-level `Cli` as well,
/// otherwise the stdio argument filter would silently drop it — which means a
/// misplaced use now parses
/// fine and would reach dispatch with nobody reading it. Refuse with a pointer
/// instead of silently ignoring. `None` = invocation is fine.
fn misplaced_tool_call_id_error(tool_call_id: Option<&str>) -> Option<String> {
    let tool_call_id = tool_call_id?;
    Some(format!(
        "top-level --tool-call-id only applies to stdio mode (wing -p ... --tool-call-id {tool_call_id}); \
         with a subcommand put it after the subcommand, e.g. `wing run --tool-call-id {tool_call_id} ...`. \
         wing refuses it here instead of ignoring it."
    ))
}

/// Error message when the top-level `--agent` is used outside stdio mode.
///
/// Stdio mode (`wing -p ... --agent ...`) is one consumer; `wing run` / `wing
/// new` / `wing acp` carry their own `--agent` (placed **after** the
/// subcommand, where it binds to the subcommand's args). The flag must live on
/// the top-level `Cli` as well, otherwise the stdio argument filter would
/// silently drop it — which means a misplaced use now parses fine and would
/// reach dispatch with nobody
/// reading it. Refuse with a pointer instead of silently ignoring. `None` =
/// invocation is fine.
fn misplaced_agent_error(agent: Option<&str>) -> Option<String> {
    let agent = agent?;
    Some(format!(
        "top-level --agent only applies to stdio mode (wing -p ... --agent {agent}); \
         with a subcommand put it after the subcommand, e.g. `wing run --agent {agent} ...`, \
         `wing new --agent {agent}` or `wing acp --agent {agent}`. wing refuses it here \
         instead of ignoring it."
    ))
}

/// Error message when `--show-secrets` is passed without `--dump-config`.
///
/// Same reasoning as the other misplaced-flag guards: the flag lives on
/// `Command::Tui` (it selects how `--dump-config` emits secret leaves), so
/// `wing tui --show-secrets` parses fine and would otherwise be a silently
/// ignored no-op — the user would believe the flag did something. Refuse with
/// a pointer instead. `None` = invocation is fine.
fn misplaced_show_secrets_error(show_secrets: bool, dump_config: bool) -> Option<String> {
    if !show_secrets || dump_config {
        return None;
    }
    Some(format!(
        "--show-secrets only applies to --dump-config \
         (`{}`); wing refuses it here instead of ignoring it.",
        crate::config::catalog::SHOW_SECRETS_HINT
    ))
}

/// `--dump-config` 的输出（纯函数：读文件由调用方做，这里只管**模式**这一个分岔）。
///
/// 默认 `Masked`：stdout 会被重定向、日志与 CI 捕获，而密文在项目其余地方的姿态是
/// "只写不回显"（后端 `get` 恒返回 `null` + 末 4 位 hint，`wing config get` 显示
/// `•••••••• 1234`）。真值只在显式 `--show-secrets` 时给（round-trip 用途）。
fn dump_config_output(doc: &serde_json::Value, show_secrets: bool) -> String {
    let mode = if show_secrets {
        crate::config::catalog::DumpMode::Raw
    } else {
        crate::config::catalog::DumpMode::Masked
    };
    crate::config::catalog::dump_config_yaml(doc, mode)
}

/// Dispatch CLI command.
pub async fn dispatch(cli: Cli) -> ExitCode {
    // Logging is initialized for **every** path — TUI, stdio and all
    // orchestration subcommands — from this single entry point. Without it the
    // CLI failed silently: e.g. a dead WS read task in `wing wait` only left a
    // tracing event that nobody was subscribed to (no subscriber = no file, no
    // stderr). Idempotent, so the TUI / stdio paths keep calling it too.
    let _log_guard = init_logging();

    // `--resume-session-at`（Claude Code 的"会话截断回滚"旗标）：wing 未实现，
    // 且**绝不静默忽略**——消费方会据此认为上下文已回退，与 wing 的实际状态
    // 错位。检查在任何副作用（起网关 / 建会话 / 发请求）之前，且对**任何**调用
    // 形态生效（stdio / 无子命令 / "顶层旗标 + 子命令"）：只要 clap 收下了它，
    // 就一定会被拒绝，不存在被谁静默吃掉的路径。
    if let Some(value) = cli.resume_session_at.as_deref() {
        eprintln!(
            "wing error: {}",
            crate::stdio::resume_session_at_error(value)
        );
        return ExitCode::FAILURE;
    }

    // stdio mode takes priority over subcommands.
    if cli.is_stdio_mode() {
        return dispatch_stdio(cli).await;
    }

    // 五条「放错位置的顶层旗标」闸门，**数组顺序即检查顺序**（多条同时放错时报哪一条
    // 是有语义的，取最靠近用户输入顺序的那条）。
    //
    // 这些旗标只服务 stdio 模式，但必须定义在顶层 `Cli` 上——否则 stdio 的参数过滤器
    // 会静默丢掉它们。代价是：放在子命令之前 clap 照样接受，却没有任何读者。静默忽略
    // 会让调用方以为自己指定的值生效了（标签没打上、id 没生效、流没开），所以一律
    // 响亮拒绝（退出码 1）：
    // - `--tag`：`wing --tag x run ...`（子命令自己的 --tag 在 RunArgs / Command::Tag 上）；
    // - `--session-id`：只有 stdio 的 create-or-adopt 读它；
    // - `--include-partial-messages`：只有 stdio 的 stream-json 输出有增量帧；
    // - `--tool-call-id` / `--agent`：`wing run` / `new` / `acp` 有自己的同名旗标
    //   （出现在子命令之后即绑定到子命令，顶层保持 None），这条只拦"放在子命令之前"。
    let misplaced = [
        misplaced_global_tag_error(&cli.tag),
        misplaced_session_id_error(cli.session_id.as_deref()),
        misplaced_include_partial_messages_error(cli.include_partial_messages),
        misplaced_tool_call_id_error(cli.tool_call_id.as_deref()),
        misplaced_agent_error(cli.agent.as_deref()),
    ];
    if let Some(message) = misplaced.into_iter().flatten().next() {
        eprintln!("wing error: {message}");
        return ExitCode::FAILURE;
    }

    match cli.command {
        Some(cmd) => match cmd {
            Command::Tui {
                host,
                port,
                dump_config,
                show_secrets,
            } => {
                if let Some(message) = misplaced_show_secrets_error(show_secrets, dump_config) {
                    eprintln!("wing error: {message}");
                    return ExitCode::FAILURE;
                }
                if dump_config {
                    // Canonical form of the *current* file (`$WING_HOME/tui/config.yaml`): the
                    // emitter is catalog-driven and shared with the settings panel's save path,
                    // so there is exactly one declaration. A broken file is reported instead of
                    // silently dumped as defaults.
                    //
                    // Secret leaves are masked unless `--show-secrets`: this output goes to
                    // stdout, which shells redirect and CI captures.
                    match crate::config::store::read_interface_doc() {
                        Ok(read) => {
                            print!("{}", dump_config_output(&read.doc, show_secrets));
                            ExitCode::SUCCESS
                        }
                        Err(e) => {
                            eprintln!("wing error: {e}");
                            ExitCode::FAILURE
                        }
                    }
                } else {
                    let gw = backend_config::read_backend_gateway_config();
                    let host = host.unwrap_or(gw.host);
                    let port = port.unwrap_or(gw.port);
                    match run_tui(&host, port).await {
                        Ok(()) => ExitCode::SUCCESS,
                        Err(e) => {
                            eprintln!("wing error: {e}");
                            ExitCode::FAILURE
                        }
                    }
                }
            }
            Command::Start { host, port } => {
                let gw = backend_config::read_backend_gateway_config();
                let host = host.unwrap_or(gw.host);
                let port = port.unwrap_or(gw.port);
                match start::start_gateway(&host, port).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => common::fail("start", e),
                }
            }
            Command::Stop => match stop::stop_gateway().await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => common::fail("stop", e),
            },
            Command::Restart { host, port } => crate::cmd::restart::run(host, port, cli.json).await,
            Command::Status => {
                status::show_status().await;
                ExitCode::SUCCESS
            }
            Command::Run(args) => crate::cmd::run::run(args, cli.json).await,
            Command::Wait {
                session_ids,
                timeout,
            } => crate::cmd::wait::run_wait(&session_ids, timeout, cli.json).await,
            Command::Ps {
                all,
                tag,
                parent,
                tree,
                watch,
            } => {
                crate::cmd::ps::run_ps(
                    all,
                    &tag,
                    parent.as_deref(),
                    crate::cmd::ps::TableMode::pick(tree),
                    cli.json,
                    watch,
                )
                .await
            }
            Command::Info { session_id } => crate::cmd::ps::run_info(&session_id, cli.json).await,
            Command::Cache {
                session_id,
                limit,
                why,
            } => {
                crate::cmd::cache::run(session_id.as_deref(), limit, why.as_deref(), cli.json).await
            }
            Command::Usage {
                since,
                until,
                by,
                metric,
                session,
                tree,
                limit,
                watch,
            } => {
                let opts = crate::cmd::usage::UsageOpts {
                    since,
                    until,
                    by,
                    metric,
                    session,
                    tree,
                    limit,
                };
                crate::cmd::usage::run(opts, cli.json, watch).await
            }
            Command::Interrupt { session_id } => {
                crate::cmd::control::run_interrupt(&session_id, cli.json).await
            }
            Command::Fork { session_id, at } => {
                crate::cmd::branch::run_fork(&session_id, &at, cli.json).await
            }
            Command::Rewind { session_id, to } => {
                crate::cmd::branch::run_rewind(&session_id, &to, cli.json).await
            }
            Command::Branches { session_id } => {
                crate::cmd::branch::run_branches(&session_id, cli.json).await
            }
            Command::Asks { session_id, wait } => {
                crate::cmd::asks::run_asks(&session_id, wait, cli.json).await
            }
            Command::Compact {
                session_id,
                instruction,
            } => {
                crate::cmd::control::run_compact(&session_id, instruction.as_deref(), cli.json)
                    .await
            }
            Command::Update(args) => crate::cmd::control::run_update(args, cli.json).await,
            Command::Reload => crate::cmd::reload::run_reload(cli.json).await,
            Command::New(args) => crate::cmd::lifecycle::run_new(args, cli.json).await,
            Command::Resume { session_id } => {
                crate::cmd::lifecycle::run_resume(&session_id, cli.json).await
            }
            Command::Tag {
                session_id,
                tags,
                remove,
                list,
            } => {
                crate::cmd::tag::run_tag(session_id.as_deref(), &tags, &remove, list, cli.json)
                    .await
            }
            Command::Release { session_ids } => {
                crate::cmd::release::run(&session_ids, cli.json).await
            }
            Command::Find {
                query,
                limit,
                session,
            } => crate::cmd::find::run(&query, limit, session.as_deref(), cli.json).await,
            Command::Archive {
                session_ids,
                restore,
                list,
            } => crate::cmd::archive::run(&session_ids, restore, list, cli.json).await,
            Command::Watch(args) => crate::cmd::watch::run(args, cli.json).await,
            Command::Wake(args) => crate::cmd::wake::run(args, cli.json).await,
            Command::Config { command } => crate::cmd::config::run(command, cli.json).await,
            Command::Tail {
                session_id,
                n,
                filter,
            } => crate::cmd::messages::run_tail(&session_id, n, &filter, cli.json).await,
            Command::Head {
                session_id,
                n,
                filter,
            } => crate::cmd::messages::run_head(&session_id, n, &filter, cli.json).await,
            Command::Models => crate::cmd::query::run_models(cli.json).await,
            Command::Tools => crate::cmd::query::run_tools(cli.json).await,
            Command::Agents => crate::cmd::query::run_agents(cli.json).await,
            Command::Acp { agent, model } => {
                crate::acp::run_acp(crate::acp::AcpArgs { agent, model }).await
            }
        },
        None => {
            // Smart default: auto-start gateway if needed, then enter TUI.
            match smart_default_tui().await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("wing error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Dispatch to stdio mode.
async fn dispatch_stdio(cli: Cli) -> ExitCode {
    use crate::stdio::{InputFormat, OutputFormat, StdioArgs};

    let output_format: OutputFormat = cli.output_format.parse().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let input_format: InputFormat = cli.input_format.parse().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });

    let prompt = cli.prompt.unwrap_or_default();

    let args = StdioArgs {
        prompt,
        model: cli.model,
        agent: cli.agent,
        resume: cli.resume,
        session_id: cli.session_id,
        resume_session_at: cli.resume_session_at,
        system_prompt: cli.system_prompt,
        append_system_prompt: cli.append_system_prompt,
        max_turns: cli.max_turns,
        effort: cli.effort,
        tools: cli.tools,
        tool_call_id: cli.tool_call_id,
        tag: cli.tag,
        output_format,
        input_format,
        include_partial_messages: cli.include_partial_messages,
        yolo: cli.yolo,
    };

    // Initialize logging for stdio mode.
    let _log_guard = crate::util::logging::init_logging();

    crate::stdio::run_stdio(args).await
}

/// Smart default: check if gateway is running, start if not, then enter TUI.
async fn smart_default_tui() -> Result<()> {
    let (host, port) = common::ensure_gateway().await?;
    run_tui(&host, port).await
}

/// 装一个"panic 时先恢复终端"的 hook。
///
/// 恢复序列就是 `tui::leave_sequence`（先关鼠标上报再离开备用屏）——与干净退出路径
/// 写的是同一串字节，panic 因此永远不会把"正在上报鼠标"的终端留给 shell。
/// 失败一律忽略：垂死的终端不能再 panic。原 hook 链在其后。
///
/// 与 [`restore_panic_hook`] 成对；调用方（[`run_tui`]）负责装卸——setup 循环只借终端，
/// 这样 setup 阶段的 panic 与正常阶段走的是同一套恢复。
fn install_panic_hook() {
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        // 会话收尾（fd 0 先还原，`disable_raw_mode` 才写得到真实 tty）必须在写离开序列之前。
        let _ = tui::end_tui_session();
        let _ = tui::leave_sequence(&mut std::io::stdout());
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(""));
        original_hook(panic_info);
    }));
}

/// RAII：退出 `run_tui` 的任何路径（含提前 `?`）都收尾 TUI 会话，绝不把终端留在 raw。
/// 没开过会话时 [`tui::end_tui_session`] 是空操作。
///
/// 会话期同时持有 SIGPIPE 的处置：终端 owner 期间 EPIPE 必须是**可恢复错误**
/// （剪贴板 helper 的 stdin、接驳的 stop pipe 都会撞上它，且都必须活下来把 raw 模式
/// 与鼠标上报关掉）——`main` 装的默认处置在这里换成 `SIG_IGN`，退出时换回去。
/// 见 `crate::util::sigpipe`。
struct TuiSessionGuard;

impl TuiSessionGuard {
    fn new() -> Self {
        crate::util::sigpipe::ignore();
        Self
    }
}

impl Drop for TuiSessionGuard {
    fn drop(&mut self) {
        let _ = tui::end_tui_session();
        crate::util::sigpipe::restore_default();
    }
}

/// 摘掉 [`install_panic_hook`] 装的自定义 hook（装回默认 hook）。
fn restore_panic_hook() {
    let _ = std::panic::take_hook();
}

/// Launch TUI: connect to gateway, init terminal, run app.
///
/// 启动前的预检：配置不可用时先跑一个
/// **无 session 的 setup 循环**，用户修好并保存后继续走下面与今天逐字相同的启动链。
/// 配置可用 ⇒ 一个分支都不进。
async fn run_tui(host: &str, port: u16) -> Result<()> {
    // Initialize logging (file only, no console output).
    let _log_guard = init_logging();
    // TUI 会话（raw + stdin 接驳 + SIGPIPE 可恢复）一旦开启就活到进程收尾；本 guard
    // 兜住所有提前返回。
    let _session = TuiSessionGuard::new();

    // Load user configuration (needed early for api_key). `mut`: setup 阶段会预览
    // Interface 根（颜色等改动当场生效），随后原样交给 run_app。
    let mut config = AppConfig::load();
    let api_key = config
        .api_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(|k| k.to_string());
    let api_key_ref = api_key.as_deref();

    // Build URLs from host:port — no string replacement needed.
    let ws_url = format!("ws://{host}:{port}/ws");
    let http_base = format!("http://{host}:{port}");

    tracing::info!("wing starting, gateway: {ws_url}");

    // Get current working directory as workspace.
    let workspace = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());

    // HTTP client（预检与会话期间共用）。
    let http = GatewayApiClient::new(http_base.clone(), api_key_ref)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    // ── 预检：配置可用吗？（最便宜的一次调用；不要把它与"网关不可达"混为一谈）──
    match setup::preflight_config(&http).await {
        setup::Preflight::Ready => {}
        setup::Preflight::Unusable { .. } => {
            let endpoint = crate::app::transport::GatewayEndpoint {
                ws_url: ws_url.clone(),
                http_base: http_base.clone(),
                api_key: api_key.clone(),
            };
            // 向导是**同进程两段 TUI** 的第一段：它开进程级会话（接驳必须早于本进程任何
            // 一次 crossterm 事件源创建）。探针判定在这里收束——向导自己的事件循环
            // （`TerminalEvents`）马上要 poll，而事件源注册之后 fd 0 就不能再换（阴性拆接驳
            // 只有这一次机会，见 `stdin_proxy::settle_paste_channel`）。
            // 判定同步阻塞当前 worker（静默终端等到预算上限：本地 150ms / SSH 600ms）——
            // 与 `ImageSupport::detect` 的既有阻塞形态同款：一次性、有界，且只发生在启动期。
            let mut terminal = tui::init_terminal(config.colors.preset)?;
            tui::stdin_proxy::settle_paste_channel();
            install_panic_hook();
            let outcome = setup::run_setup_tui(&mut terminal, &http, &mut config, &endpoint).await;
            restore_panic_hook();
            // 先记下屏恢复的结果；会话收尾按分支单独走（Ready 时留给主 TUI 共用）。
            let screen = tui::restore_terminal(&mut terminal);
            match outcome {
                Err(e) => {
                    tui::end_tui_session()?;
                    return Err(e);
                }
                Ok(setup::SetupOutcome::Quit) => {
                    // 终端恢复后打印：配置仍不可用时的出路。路径取后端权威值，
                    // 拿不到就省略那半句。会话必须先收尾，否则 raw mode 下的 eprintln 会
                    // 变成阶梯状输出。
                    tui::end_tui_session()?;
                    let config_path = http
                        .settings_get()
                        .await
                        .ok()
                        .map(|state| state.config_path);
                    eprintln!("{}", setup::quit_note(config_path.as_deref()));
                    return Ok(());
                }
                Ok(setup::SetupOutcome::Ready) => screen?,
            }
        }
        setup::Preflight::Failed(e) => {
            anyhow::bail!("{}", setup::preflight_failure_message(&http_base, &e));
        }
    }

    // 1. WS connect (get client_id).
    let gateway = GatewayClient::connect(&ws_url, api_key_ref)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to connect to gateway at {ws_url}: {e}\n\
                 Make sure the gateway is running: wing start"
            )
        })?;

    tracing::info!(client_id = %gateway.client_id(), "WS connected");

    let endpoint = crate::app::transport::GatewayEndpoint {
        ws_url,
        http_base: http_base.clone(),
        api_key: api_key.clone(),
    };
    let transport = Transport::new(gateway, http);
    let preset = config.colors.preset;
    let app = crate::app::new_draft_app(&transport, config, workspace).await?;

    // Initialize terminal（会话已在向导段开启；这里是第二段，只写进入序列）。
    let mut terminal = tui::init_terminal(preset)?;

    // Set up panic hook to restore terminal on panic (see `install_panic_hook`).
    install_panic_hook();

    let result = run_app(&mut terminal, transport, app, endpoint).await;

    // Restore terminal：屏恢复（离开序列）与会话收尾都要跑，谁都别短路谁。
    let screen = tui::restore_terminal(&mut terminal);
    let session = tui::end_tui_session();
    restore_panic_hook();
    screen?;
    session?;

    match result {
        Ok(exit) => {
            // 终端恢复**之后**取一次账本并打印退出摘要（仅 TUI 形态；stdio /
            // acp 的 stdout 是协议通道，绝不到这里）。取数有界（2s）——挂在
            // 网关上的请求不该让用户对着备用屏等，失败即降级。
            exit_summary::print_exit_summary(&http_base, api_key.as_deref(), &exit).await;
            tracing::info!("wing exited cleanly");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misplaced_global_tag_is_rejected_outside_stdio() {
        assert!(misplaced_global_tag_error(&[]).is_none());

        let message = misplaced_global_tag_error(&["executor".to_string()])
            .expect("tags outside stdio mode must be rejected");
        assert!(message.contains("stdio"), "{message}");
        assert!(message.contains("wing run --tag"), "{message}");
    }

    /// `-w/--watch` 只长在真正消费它的两个子命令上：写在别处是用法错误
    /// （`clap` 的 `UnknownArgument`，退出码 2），不是静默 no-op。
    #[test]
    fn watch_is_accepted_only_by_ps_and_usage() {
        for argv in [
            ["wing", "ps", "-w"],
            ["wing", "ps", "--watch"],
            ["wing", "usage", "-w"],
            ["wing", "usage", "--watch"],
        ] {
            let cli = Cli::try_parse_from(argv).expect("parses");
            let watch = match cli.command {
                Some(Command::Ps { watch, .. }) | Some(Command::Usage { watch, .. }) => watch,
                other => panic!("expected ps/usage, got {other:?}"),
            };
            assert!(watch, "{argv:?} must set the flag");
        }

        let rejected: [&[&str]; 3] = [
            &["wing", "tail", "sid", "-w"],
            &["wing", "-w", "ps"],
            &["wing", "info", "sid", "--watch"],
        ];
        for argv in rejected {
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "{argv:?} must be rejected instead of silently ignored"
            );
        }
    }

    /// `TuiSessionGuard` 是「终端 owner 期间 EPIPE 必须是可恢复错误」的接线点：
    /// 会话期 `SIG_IGN`、退出时恢复默认。不需要 tty 就能断言处置本身。
    #[cfg(unix)]
    #[test]
    fn the_tui_session_owns_the_sigpipe_disposition() {
        /// 读回当前处置并复原（`signal` 返回**前一个** handler）。
        fn disposition(restore: libc::sighandler_t) -> libc::sighandler_t {
            // SAFETY: 只在本进程装 / 读 SIGPIPE 的处置，调用方负责复原。
            unsafe { libc::signal(libc::SIGPIPE, restore) }
        }

        let previous = disposition(libc::SIG_IGN);
        // 从「流式前端的处置」进 TUI：会话期必须把 EPIPE 变回可恢复错误。
        crate::util::sigpipe::restore_default();
        {
            let _session = TuiSessionGuard::new();
            assert_eq!(
                disposition(libc::SIG_IGN),
                libc::SIG_IGN,
                "a terminal owner must keep EPIPE a recoverable error"
            );
        }
        assert_eq!(
            disposition(libc::SIG_IGN),
            libc::SIG_DFL,
            "leaving the TUI must give the stream disposition back"
        );
        let _ = previous;
    }

    /// `wing ps` 的两个血缘旗标：`--parent` 收一个会话 id、`--tree` 是布尔；
    /// 语义（隐含 --all / JSON 优先）在 `cmd::ps` 的 help 与实现里。
    #[test]
    fn clap_parses_ps_lineage_flags() {
        let cli = Cli::try_parse_from(["wing", "ps"]).expect("parses");
        match cli.command {
            Some(Command::Ps { parent, tree, .. }) => {
                assert_eq!(parent, None);
                assert!(!tree);
            }
            other => panic!("expected ps, got {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["wing", "ps", "--parent", "upstream", "--tree"]).expect("parses");
        match cli.command {
            Some(Command::Ps { parent, tree, .. }) => {
                assert_eq!(parent.as_deref(), Some("upstream"));
                assert!(tree);
            }
            other => panic!("expected ps, got {other:?}"),
        }
    }

    /// `wing cache` 的三种形态：省略 session（解析最近活跃）、`--limit` / `--why`、
    /// 以及 `--json`。`--limit` 的取值范围是运行时闸门（`cmd::cache::validate_limit`），
    /// 所以 clap 收下 0 也照样解析成功。
    #[test]
    fn clap_parses_cache_shapes() {
        let cli = Cli::try_parse_from(["wing", "cache"]).expect("parses");
        match cli.command {
            Some(Command::Cache {
                session_id,
                limit,
                why,
            }) => {
                assert_eq!(session_id, None);
                assert_eq!(limit, crate::cmd::cache::DEFAULT_LIMIT);
                assert_eq!(why, None);
            }
            other => panic!("expected cache, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "cache", "sid-1", "--limit", "50", "--why", "2"])
            .expect("parses");
        match cli.command {
            Some(Command::Cache {
                session_id,
                limit,
                why,
            }) => {
                assert_eq!(session_id.as_deref(), Some("sid-1"));
                assert_eq!(limit, 50);
                assert_eq!(why.as_deref(), Some("2"));
            }
            other => panic!("expected cache, got {other:?}"),
        }

        // `--json` 是全局旗标，落在 Cli 上（不在子命令里）。
        let cli = Cli::try_parse_from(["wing", "cache", "--json"]).expect("parses");
        assert!(cli.json);
        assert!(matches!(cli.command, Some(Command::Cache { .. })));
    }

    /// `wing find` 的三种形态：位置参数检索词、`--limit` / `--session`、以及 `--json`。
    /// `--limit` 的取值范围是运行时闸门（`cmd::find::validate_limit`），clap 收下 0 也
    /// 照样解析成功。
    #[test]
    fn clap_parses_find_shapes() {
        let cli = Cli::try_parse_from(["wing", "find", "socksio"]).expect("parses");
        match cli.command {
            Some(Command::Find {
                query,
                limit,
                session,
            }) => {
                assert_eq!(query, "socksio");
                assert_eq!(limit, crate::cmd::find::DEFAULT_LIMIT);
                assert_eq!(session, None);
            }
            other => panic!("expected find, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "wing",
            "find",
            "模型",
            "--limit",
            "50",
            "--session",
            "sid-1",
        ])
        .expect("parses");
        match cli.command {
            Some(Command::Find {
                query,
                limit,
                session,
            }) => {
                assert_eq!(query, "模型");
                assert_eq!(limit, 50);
                assert_eq!(session.as_deref(), Some("sid-1"));
            }
            other => panic!("expected find, got {other:?}"),
        }

        // 检索词是位置参数：缺了它 clap 直接报错（不发一次必然 422 的请求）。
        let err = Cli::try_parse_from(["wing", "find"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        // `--json` 是全局旗标，落在 Cli 上（不在子命令里）。
        let cli = Cli::try_parse_from(["wing", "find", "socksio", "--json"]).expect("parses");
        assert!(cli.json);
        assert!(matches!(cli.command, Some(Command::Find { .. })));
    }

    #[test]
    fn clap_parses_top_level_tag_before_subcommand() {
        // 这正是 guard 存在的理由：clap 接受这种写法（flag 绑在顶层），
        // 若不放行闸门，标签会被静默丢弃。
        let cli = Cli::try_parse_from(["wing", "--tag", "executor", "ps"]).expect("parses");
        assert_eq!(cli.tag, vec!["executor".to_string()]);
        assert!(matches!(cli.command, Some(Command::Ps { .. })));
        assert!(misplaced_global_tag_error(&cli.tag).is_some());
    }

    #[test]
    fn clap_parses_archive_shapes() {
        use crate::cmd::archive;

        // 三种形态：默认归档（多 id）、--restore、--list。
        let cli = Cli::try_parse_from(["wing", "archive", "s1", "s2"]).expect("ids");
        let Some(Command::Archive {
            session_ids,
            restore,
            list,
        }) = cli.command
        else {
            panic!("expected archive command");
        };
        assert_eq!(session_ids, vec!["s1".to_string(), "s2".to_string()]);
        assert!(!restore && !list);

        let cli =
            Cli::try_parse_from(["wing", "archive", "--restore", "s1"]).expect("restore flag");
        let Some(Command::Archive {
            session_ids,
            restore,
            list,
        }) = cli.command
        else {
            panic!("expected archive command");
        };
        assert!(restore && !list);
        assert_eq!(session_ids, vec!["s1".to_string()]);

        let cli = Cli::try_parse_from(["wing", "archive", "--list"]).expect("list flag");
        let Some(Command::Archive {
            session_ids,
            restore,
            list,
        }) = cli.command
        else {
            panic!("expected archive command");
        };
        assert!(list && !restore && session_ids.is_empty());

        // 形态互斥由 archive 模块自己的校验守（网关不可达前就得失败）。
        assert!(archive::validate(&[] as &[String], true, false).is_err());
        assert!(archive::validate(&["s1".to_string()], false, true).is_err());
        assert!(archive::validate(&[] as &[String], false, true).is_ok());
    }

    #[test]
    fn clap_parses_session_id_in_both_forms() {
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--session-id=abc-123"]).expect("=");
        assert_eq!(cli.session_id.as_deref(), Some("abc-123"));

        let cli =
            Cli::try_parse_from(["wing", "-p", "hi", "--session-id", "abc-123"]).expect("space");
        assert_eq!(cli.session_id.as_deref(), Some("abc-123"));

        let cli = Cli::try_parse_from(["wing", "-p", "hi"]).expect("absent");
        assert_eq!(cli.session_id, None);
    }

    #[test]
    fn clap_parses_resume_session_at_in_both_forms() {
        // 两种传送形式都必须命中（否则它会退回"未知参数丢弃"路径——正是本步要
        // 消灭的静默忽略）。
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--resume-session-at=3"]).expect("=");
        assert_eq!(cli.resume_session_at.as_deref(), Some("3"));

        let cli =
            Cli::try_parse_from(["wing", "-p", "hi", "--resume-session-at", "3"]).expect("space");
        assert_eq!(cli.resume_session_at.as_deref(), Some("3"));
    }

    #[test]
    fn misplaced_session_id_is_rejected_outside_stdio() {
        assert!(misplaced_session_id_error(None).is_none());

        let message = misplaced_session_id_error(Some("abc"))
            .expect("session id outside stdio mode must be rejected");
        assert!(message.contains("stdio"), "{message}");
        assert!(message.contains("--session-id"), "{message}");

        // clap 接受这种写法（flag 绑在顶层）——guard 是唯一防线。
        let cli = Cli::try_parse_from(["wing", "--session-id", "abc", "ps"]).expect("parses");
        assert_eq!(cli.session_id.as_deref(), Some("abc"));
        assert!(misplaced_session_id_error(cli.session_id.as_deref()).is_some());
    }

    #[test]
    fn stdio_invocation_keeps_session_id() {
        // stdio 模式下 `--session-id` 是正式参数：`dispatch` 在 `is_stdio_mode()`
        // 分支之后才走到"放错位置"闸门，因此这条路径不会被拦下。
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--session-id=abc"]).expect("parses");
        assert!(cli.is_stdio_mode());
        assert_eq!(cli.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn clap_parses_include_partial_messages() {
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--include-partial-messages"])
            .expect("parses");
        assert!(cli.include_partial_messages);
        assert!(cli.is_stdio_mode());

        let cli = Cli::try_parse_from(["wing", "-p", "hi"]).expect("absent");
        assert!(!cli.include_partial_messages);
    }

    #[test]
    fn clap_parses_the_model_id_and_rejects_the_removed_provider_flag() {
        // `--model` 的值是 model_id（引用词）——原样进 StdioArgs / override。
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--model", "ds-flash"]).expect("parses");
        assert_eq!(cli.model.as_deref(), Some("ds-flash"));

        // `--provider` 已删除：clap 直接报未知参数（不写兼容、不写引导）。
        for argv in [
            vec!["wing", "-p", "hi", "--provider", "qoder"],
            vec!["wing", "-p", "hi", "--provider=qoder"],
            vec!["wing", "run", "-p", "hi", "--provider", "qoder"],
        ] {
            let Err(err) = Cli::try_parse_from(argv.clone()) else {
                panic!("--provider must be rejected, got {argv:?}");
            };
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
            assert!(err.to_string().contains("--provider"), "{err}");
        }
    }

    #[test]
    fn misplaced_include_partial_messages_is_rejected_outside_stdio() {
        assert!(misplaced_include_partial_messages_error(false).is_none());

        let message = misplaced_include_partial_messages_error(true)
            .expect("outside stdio mode the flag must be rejected");
        assert!(message.contains("stdio"), "{message}");
        assert!(message.contains("--include-partial-messages"), "{message}");

        // clap 接受这种写法（flag 绑在顶层）——guard 是唯一防线。
        let cli =
            Cli::try_parse_from(["wing", "--include-partial-messages", "ps"]).expect("parses");
        assert!(cli.include_partial_messages);
        assert!(misplaced_include_partial_messages_error(cli.include_partial_messages).is_some());

        // stdio 模式：`dispatch` 在 is_stdio_mode() 分支之后才走到闸门，不受影响。
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--include-partial-messages"])
            .expect("parses");
        assert!(cli.is_stdio_mode());
    }

    /// `--dump-config` 的默认方向是**掩码**：CLI 这一处必须传 `Masked`
    /// （保存路径那一处传 `Raw`，见 `config/store.rs::the_save_path_writes_the_real_secret_never_the_mask`）。
    #[test]
    fn dump_config_output_masks_by_default_and_raw_with_show_secrets() {
        let doc = serde_json::json!({"api_key": "sk-dump-secret-9999"});

        let masked = dump_config_output(&doc, false);
        assert!(!masked.contains("sk-dump-secret-9999"), "{masked}");
        assert!(masked.contains("已掩码（•••••••• 9999）"), "{masked}");
        assert!(
            masked.contains(crate::config::catalog::SHOW_SECRETS_HINT),
            "{masked}"
        );

        let raw = dump_config_output(&doc, true);
        assert!(raw.contains("api_key: sk-dump-secret-9999"), "{raw}");
        assert!(!raw.contains('•'), "{raw}");
    }

    /// `--show-secrets` 只在 `--dump-config` 上有意义；单独出现时**拒绝**（不是静默忽略）。
    #[test]
    fn clap_parses_show_secrets_only_on_dump_config() {
        let cli = Cli::try_parse_from(["wing", "tui", "--dump-config"]).expect("parses");
        match cli.command {
            Some(Command::Tui {
                dump_config,
                show_secrets,
                ..
            }) => {
                assert!(dump_config);
                assert!(!show_secrets, "默认掩码");
                assert!(misplaced_show_secrets_error(show_secrets, dump_config).is_none());
            }
            other => panic!("expected the tui subcommand, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "tui", "--dump-config", "--show-secrets"])
            .expect("parses");
        match cli.command {
            Some(Command::Tui {
                dump_config,
                show_secrets,
                ..
            }) => {
                assert!(dump_config && show_secrets);
                assert!(misplaced_show_secrets_error(show_secrets, dump_config).is_none());
            }
            other => panic!("expected the tui subcommand, got {other:?}"),
        }

        // 单独出现：clap 收下（flag 绑在 Tui 上），guard 必须拒绝并指向 --dump-config。
        let cli = Cli::try_parse_from(["wing", "tui", "--show-secrets"]).expect("parses");
        match cli.command {
            Some(Command::Tui {
                dump_config,
                show_secrets,
                ..
            }) => {
                assert!(!dump_config && show_secrets);
                let message = misplaced_show_secrets_error(show_secrets, dump_config)
                    .expect("outside --dump-config the flag must be rejected");
                assert!(message.contains("--dump-config"), "{message}");
                assert!(message.contains("--show-secrets"), "{message}");
            }
            other => panic!("expected the tui subcommand, got {other:?}"),
        }

        // 不误伤：没传旗标时永远放行。
        assert!(misplaced_show_secrets_error(false, false).is_none());
        assert!(misplaced_show_secrets_error(false, true).is_none());

        // 顶层形态不存在（`wing --dump-config` / `wing --show-secrets` 都是 clap 错误）：
        // 真形态是 `wing tui --dump-config`，任务书里的顶层写法要按真值改写。
        for argv in [
            vec!["wing", "--dump-config"],
            vec!["wing", "--dump-config", "--show-secrets"],
            vec!["wing", "--show-secrets"],
        ] {
            let Err(err) = Cli::try_parse_from(argv.clone()) else {
                panic!("top-level form must not parse, got {argv:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{argv:?}"
            );
        }
    }

    // ── 控制面子命令（clap 形态） ──────────────────────────────

    #[test]
    fn clap_parses_the_branch_commands() {
        let cli = Cli::try_parse_from(["wing", "branches", "sid-1"]).expect("branches");
        assert!(matches!(
            cli.command,
            Some(Command::Branches { ref session_id }) if session_id == "sid-1"
        ));

        let cli = Cli::try_parse_from(["wing", "fork", "sid-1", "--at", "u-1"]).expect("fork");
        match cli.command {
            Some(Command::Fork { session_id, at }) => {
                assert_eq!((session_id.as_str(), at.as_str()), ("sid-1", "u-1"));
            }
            other => panic!("expected fork, got {other:?}"),
        }
        // uuid 是 --at / --to 的**值**（不是位置参数）：缺了它 clap 直接报错。
        let err = Cli::try_parse_from(["wing", "fork", "sid-1"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let cli =
            Cli::try_parse_from(["wing", "rewind", "sid-1", "--to", "current"]).expect("rewind");
        match cli.command {
            Some(Command::Rewind { session_id, to }) => {
                assert_eq!((session_id.as_str(), to.as_str()), ("sid-1", "current"));
            }
            other => panic!("expected rewind, got {other:?}"),
        }
    }

    #[test]
    fn clap_parses_interrupt_and_its_int_alias() {
        for name in ["interrupt", "int"] {
            let cli = Cli::try_parse_from(["wing", name, "sid-1"]).expect(name);
            assert!(
                matches!(cli.command, Some(Command::Interrupt { ref session_id }) if session_id == "sid-1"),
                "{name}"
            );
        }
    }

    #[test]
    fn clap_parses_compact_with_and_without_instruction() {
        let cli = Cli::try_parse_from(["wing", "compact", "sid-1"]).expect("no instruction");
        assert!(matches!(
            cli.command,
            Some(Command::Compact { ref session_id, instruction: None }) if session_id == "sid-1"
        ));

        let cli =
            Cli::try_parse_from(["wing", "compact", "sid-1", "keep the TODOs"]).expect("with");
        match cli.command {
            Some(Command::Compact { instruction, .. }) => {
                assert_eq!(instruction.as_deref(), Some("keep the TODOs"));
            }
            other => panic!("expected compact, got {other:?}"),
        }
    }

    #[test]
    fn clap_parses_all_update_flags() {
        let cli = Cli::try_parse_from([
            "wing",
            "update",
            "sid-1",
            "--model",
            "ds-flash",
            "--agent",
            "executor",
            "--title",
            "nightly",
            "--effort",
            "high",
            "--workspace",
            "/tmp/ws",
            "--tools",
            "core.Bash,Read",
        ])
        .expect("update");
        match cli.command {
            Some(Command::Update(args)) => {
                assert_eq!(args.session_id, "sid-1");
                assert_eq!(args.model.as_deref(), Some("ds-flash"));
                assert_eq!(args.agent.as_deref(), Some("executor"));
                assert_eq!(args.title.as_deref(), Some("nightly"));
                assert_eq!(args.effort.as_deref(), Some("high"));
                assert_eq!(args.workspace.as_deref(), Some("/tmp/ws"));
                assert_eq!(args.tools.as_deref(), Some("core.Bash,Read"));
                assert!(args.thinking.is_none() && args.yolo.is_none());
            }
            other => panic!("expected update, got {other:?}"),
        }
    }

    /// on/off 三形态：裸旗标（= on）、空格取值、`=` 取值；`true` / `false` 是别名。
    /// 裸旗标后紧跟另一个旗标不能被吞成它的值（clap 的 `num_args(0..=1)` 语义）。
    #[test]
    fn clap_parses_update_on_off_flags_in_every_form() {
        use crate::cmd::control::OnOff;

        let cli = Cli::try_parse_from(["wing", "update", "sid", "--yolo"]).expect("bare");
        match cli.command {
            Some(Command::Update(args)) => assert_eq!(args.yolo, Some(OnOff::On)),
            other => panic!("expected update, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "update", "sid", "--yolo", "off"]).expect("space");
        match cli.command {
            Some(Command::Update(args)) => assert_eq!(args.yolo, Some(OnOff::Off)),
            other => panic!("expected update, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "update", "sid", "--thinking=off"]).expect("equals");
        match cli.command {
            Some(Command::Update(args)) => assert_eq!(args.thinking, Some(OnOff::Off)),
            other => panic!("expected update, got {other:?}"),
        }

        // 别名形态。
        let cli = Cli::try_parse_from(["wing", "update", "sid", "--thinking", "false"])
            .expect("true/false alias");
        match cli.command {
            Some(Command::Update(args)) => assert_eq!(args.thinking, Some(OnOff::Off)),
            other => panic!("expected update, got {other:?}"),
        }

        // 裸旗标 + 下一个旗标：`--thinking` 不能被吃掉 `--title` 的值。
        let cli = Cli::try_parse_from(["wing", "update", "sid", "--thinking", "--title", "t"])
            .expect("bare followed by another flag");
        match cli.command {
            Some(Command::Update(args)) => {
                assert_eq!(args.thinking, Some(OnOff::On));
                assert_eq!(args.title.as_deref(), Some("t"));
            }
            other => panic!("expected update, got {other:?}"),
        }
    }

    #[test]
    fn clap_parses_reload_new_and_resume() {
        let cli = Cli::try_parse_from(["wing", "reload"]).expect("reload");
        assert!(matches!(cli.command, Some(Command::Reload)));

        let cli = Cli::try_parse_from([
            "wing",
            "new",
            "--workspace",
            "/tmp/ws",
            "--agent",
            "executor",
            "--tag",
            "a,b",
        ])
        .expect("new");
        match cli.command {
            Some(Command::New(args)) => {
                assert_eq!(args.workspace.as_deref(), Some("/tmp/ws"));
                assert_eq!(args.agent.as_deref(), Some("executor"));
                assert_eq!(args.tag, vec!["a".to_string(), "b".to_string()]);
            }
            other => panic!("expected new, got {other:?}"),
        }

        // `--template` 已改名 `--agent`：旧拼写直接报未知参数（不留别名）。
        let err = Cli::try_parse_from(["wing", "new", "--template", "executor"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert!(err.to_string().contains("--template"), "{err}");

        let cli = Cli::try_parse_from(["wing", "resume", "sid-1"]).expect("resume");
        assert!(matches!(
            cli.command,
            Some(Command::Resume { ref session_id }) if session_id == "sid-1"
        ));
    }

    /// `wing run --tool-call-id`（Ask 定向回答）：值是 call id，可重复给出最后一次生效。
    #[test]
    fn clap_parses_run_tool_call_id() {
        let cli = Cli::try_parse_from([
            "wing",
            "run",
            "-r",
            "sid",
            "-p",
            "answer",
            "--tool-call-id",
            "call-42",
        ])
        .expect("run with tool call id");
        match cli.command {
            Some(Command::Run(args)) => {
                assert_eq!(args.tool_call_id.as_deref(), Some("call-42"));
            }
            other => panic!("expected run, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "run", "-p", "hi"]).expect("run without");
        match cli.command {
            Some(Command::Run(args)) => assert!(args.tool_call_id.is_none()),
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// `wing run --agent`：创建时会话用指定 agent 模板；不给 = 网关默认。
    /// 值可长可短；`--agent=name` 与 `--agent name` 两种形式都命中。
    #[test]
    fn clap_parses_run_agent() {
        let cli = Cli::try_parse_from(["wing", "run", "-p", "hi", "--agent", "executor"])
            .expect("run with agent");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.agent.as_deref(), Some("executor")),
            other => panic!("expected run, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "run", "-p", "hi", "--agent=executor"])
            .expect("equals form");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.agent.as_deref(), Some("executor")),
            other => panic!("expected run, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["wing", "run", "-p", "hi"]).expect("run without");
        match cli.command {
            Some(Command::Run(args)) => assert!(args.agent.is_none()),
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// 两处 stdio 判定必须对同一 argv 给出同一答案：clap 之前的原始 argv 扫描
    /// （`stdio::is_stdio_mode`，决定要不要过滤未知参数）与解析之后的
    /// `Cli::is_stdio_mode`（决定分发）。判定不一致的后果是"该过滤的没过滤"
    /// （未知参数被 clap 拒绝）或"参数被静默吃掉"，两类都是静默错误。
    #[test]
    fn both_stdio_mode_detections_agree_on_the_same_argv() {
        for argv in [
            vec!["wing", "-p", "hi"],
            vec!["wing", "--prompt", "hi"],
            vec!["wing", "--prompt=hi"],
            vec!["wing", "-p=hi"],
            vec!["wing", "--input-format", "stream-json"],
            vec!["wing", "--input-format=stream-json"],
            vec!["wing", "--input-format", "text"],
            vec!["wing", "-p", "hi", "--output-format", "stream-json"],
            vec!["wing"],
            vec!["wing", "ps"],
            vec!["wing", "--json", "ps"],
        ] {
            let parsed = Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"))
                .is_stdio_mode();
            let raw: Vec<String> = argv[1..].iter().map(|arg| arg.to_string()).collect();
            assert_eq!(
                parsed,
                crate::stdio::is_stdio_mode(&raw),
                "{argv:?}: 解析后的判定与原始 argv 扫描不一致"
            );
        }
    }

    /// 顶层 `--agent`（stdio 模式）与子命令版并存：出现在子命令之后绑定到
    /// 子命令参数，顶层保持 None——两条路径互不干扰；放在子命令之前由放错
    /// 位置闸门拒绝。
    #[test]
    fn clap_parses_agent_on_both_levels() {
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--agent", "executor"]).expect("stdio");
        assert!(cli.is_stdio_mode());
        assert_eq!(cli.agent.as_deref(), Some("executor"));
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from(["wing", "run", "-p", "hi", "--agent", "executor"])
            .expect("subcommand form");
        assert_eq!(cli.agent, None, "子命令形态的顶层保持 None");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.agent.as_deref(), Some("executor")),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn misplaced_agent_is_rejected_outside_stdio() {
        assert!(misplaced_agent_error(None).is_none());

        let message =
            misplaced_agent_error(Some("executor")).expect("outside stdio mode must be rejected");
        assert!(message.contains("stdio"), "{message}");
        assert!(message.contains("--agent"), "{message}");
        // 同样自带 --agent 的子命令都要给出正确落点（acp 是第三个）。
        assert!(message.contains("wing run --agent"), "{message}");
        assert!(message.contains("wing new --agent"), "{message}");
        assert!(message.contains("wing acp --agent"), "{message}");

        // clap 接受这种写法（flag 绑在顶层）——guard 是唯一防线。
        let cli = Cli::try_parse_from(["wing", "--agent", "executor", "ps"]).expect("parses");
        assert_eq!(cli.agent.as_deref(), Some("executor"));
        assert!(misplaced_agent_error(cli.agent.as_deref()).is_some());

        // stdio 模式：`dispatch` 在 is_stdio_mode() 分支之后才走到闸门，不受影响。
        let cli = Cli::try_parse_from(["wing", "-p", "hi", "--agent", "executor"]).expect("parses");
        assert!(cli.is_stdio_mode());
        assert_eq!(cli.agent.as_deref(), Some("executor"));
    }

    /// 顶层 `--tool-call-id`（stdio 模式）与 `wing run` 的子命令版并存：
    /// 出现在子命令之后绑定到 `RunArgs`，顶层保持 None——两条路径互不干扰。
    ///
    /// 顶层那份存在的理由是 stdio 参数过滤器（`filter_unknown_args`）：`-p`
    /// 一出现它就按 stdio 语义丢未知长旗标，而它只认顶层定义——子命令旗标
    /// 会被静默丢掉（这正是本步要消灭的形态）。
    #[test]
    fn clap_parses_tool_call_id_on_both_levels() {
        // stdio 形态：顶层字段。guard 不在这条路径上被询问（dispatch 先走
        // is_stdio_mode 分支返回），`is_stdio_mode` 就是它的保护。
        let cli =
            Cli::try_parse_from(["wing", "-p", "answer", "-r", "sid", "--tool-call-id", "c1"])
                .expect("stdio form");
        assert!(cli.is_stdio_mode());
        assert_eq!(cli.tool_call_id.as_deref(), Some("c1"));

        // 子命令形态：绑定到 RunArgs，顶层为 None（guard 因此不会误伤）。
        let cli = Cli::try_parse_from(["wing", "run", "-p", "answer", "--tool-call-id", "c2"])
            .expect("run form");
        assert_eq!(cli.tool_call_id, None);
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.tool_call_id.as_deref(), Some("c2")),
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// 放错位置（子命令之前 / 没有子命令却不在 stdio）的顶层 `--tool-call-id`
    /// 被显式拒绝，而不是静默忽略。
    #[test]
    fn misplaced_tool_call_id_is_rejected_outside_stdio() {
        assert!(misplaced_tool_call_id_error(None).is_none());

        let message = misplaced_tool_call_id_error(Some("c1")).expect("must be rejected");
        assert!(message.contains("stdio"), "{message}");
        assert!(message.contains("--tool-call-id"), "{message}");

        // clap 接受这种写法（flag 绑在顶层）——guard 是唯一防线。
        let cli = Cli::try_parse_from(["wing", "--tool-call-id", "c1", "ps"]).expect("parses");
        assert_eq!(cli.tool_call_id.as_deref(), Some("c1"));
        assert!(!cli.is_stdio_mode());
        assert!(misplaced_tool_call_id_error(cli.tool_call_id.as_deref()).is_some());
    }
}
