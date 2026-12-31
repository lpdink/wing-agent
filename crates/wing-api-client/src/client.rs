//! [`GatewayClient`] — Wing Gateway 的 HTTP API 客户端。

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderMap};
use reqwest::{Client, ClientBuilder, Method, RequestBuilder, Response, StatusCode};
use tokio::sync::OnceCell;

use crate::error::{ApiClientError, extract_api_error};
use crate::models::*;
use crate::session_json::{self, Scope};

/// 常规请求的 client 级超时。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const MEMORY_PATH: &str = "/api/memory";

/// 手动压缩的请求预算：网关给 1200s（`gateway/internal/session/compact.go`），客户端留 100s
/// 余量——长压缩在客户端先超时会让前端以为失败，后端却已经把链换成了摘要。
const COMPACT_TIMEOUT: Duration = Duration::from_secs(1300);

/// 旁路提问（`/btw`）的请求预算：一次模型调用，服务端不设上限。300s 覆盖
/// 「推理模型 + 长思考」的尾部，又不会让一张卡片在死连接上永久挂住（客户端的默认 60s
/// 对一次完整调用太短——超时会把还在飞的答案判成失败）。
const ASIDE_TIMEOUT: Duration = Duration::from_secs(300);

/// Gateway 默认端口。
pub const DEFAULT_PORT: u16 = 32523;

/// 字节直出端点（`GET /api/session/media`）的响应体上限。
///
/// 16 MiB = 图片管线的单文件上限（`ui::image::DEFAULT_FILE_BYTES`）：比它更大的字节到本机
/// 也解码不了，缓冲到那个尺寸之上只是白占内存。远端若真配了更大的 `images.max_bytes`，
/// 这张图在客户端降级为「取不到」（captions 留着），而不是把进程的内存交给它。
pub const MAX_MEDIA_BODY_BYTES: usize = 16 * 1024 * 1024;

/// `GET /api/usage` 的查询参数：`None` / `false` = 不发这个参数，让网关用自己的缺省。
///
/// 顺序固定（`since` → `until` → `group_by` → `session_id` → `tree` → `limit`），
/// 因为「CLI 到底发了什么」本身就是契约的一半（见 `tests/usage_e2e.rs` 的逐字断言）。
#[derive(Debug, Clone, Default)]
pub struct UsageQuery {
    /// `YYYY-MM-DD` 或字面量 `all`（= 有审计流水的第一天）。
    pub since: Option<String>,
    /// `YYYY-MM-DD`（缺省 = 今天，网关本地时区）。
    pub until: Option<String>,
    /// `day` | `model` | `session` | `tool` | `workspace` | `agent` | `origin`。
    pub group_by: Option<String>,
    /// 把范围收敛到某会话（`tree` 时再带上全部子孙）。
    pub session_id: Option<String>,
    /// 含子孙会话（必须配 `session_id`，否则端点 400）。
    pub tree: bool,
    /// 排行类维度的行数上限（1..=200）。
    pub limit: Option<u32>,
}

impl UsageQuery {
    /// 线格式的查询参数（顺序即发出顺序）。
    pub fn pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs: Vec<(&'static str, String)> = Vec::new();
        for (name, value) in [
            ("since", self.since.as_ref()),
            ("until", self.until.as_ref()),
            ("group_by", self.group_by.as_ref()),
            ("session_id", self.session_id.as_ref()),
        ] {
            if let Some(value) = value {
                pairs.push((name, value.clone()));
            }
        }
        if self.tree {
            pairs.push(("tree", "true".to_string()));
        }
        if let Some(limit) = self.limit {
            pairs.push(("limit", limit.to_string()));
        }
        pairs
    }
}

/// Wing Gateway HTTP API 客户端。
///
/// # Example
///
/// ```no_run
/// # use wing_api_client::models::CreateSessionRequest;
/// # use wing_api_client::GatewayClient;
/// # async fn example() -> Result<(), wing_api_client::ApiClientError> {
/// let client = GatewayClient::new("http://127.0.0.1:32523", None)?;
///
/// // 创建 session
/// let req = CreateSessionRequest::default();
/// let session = client.create_session(&req).await?;
/// println!("created session: {}", session.session_id);
///
/// // 健康检查
/// let health = client.health().await?;
/// println!("status: {}, version: {}", health.status, health.version);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct GatewayClient {
    http: Client,
    base_url: String,
    auth_headers: HeaderMap,
    memory_writer: Arc<OnceCell<Client>>,
}

impl GatewayClient {
    /// 创建新的 client。
    ///
    /// `base_url` 通常是 `"http://127.0.0.1:32523"`。
    /// `api_key` 为 `Some` 且非空时，所有请求自动携带
    /// `Authorization: Bearer <key>` header。
    pub fn new(base_url: impl Into<String>, api_key: Option<&str>) -> Result<Self, ApiClientError> {
        let auth_headers = build_auth_headers(api_key)?;
        let http = gateway_http_builder(auth_headers.clone()).build()?;
        Ok(Self {
            http,
            base_url: base_url.into(),
            auth_headers,
            memory_writer: Arc::new(OnceCell::new()),
        })
    }

    /// 使用默认地址 (`http://127.0.0.1:{DEFAULT_PORT}`) 创建 client。
    pub fn localhost(api_key: Option<&str>) -> Result<Self, ApiClientError> {
        Self::new(format!("http://127.0.0.1:{DEFAULT_PORT}"), api_key)
    }

    // ============================================================
    // Session 生命周期
    // ============================================================

    /// Preview agent settings for a workspace without creating a session.
    pub async fn resolve_agent(
        &self,
        request: &ResolveAgentRequest,
    ) -> Result<ResolvedAgent, ApiClientError> {
        self.post_json("/api/agent/resolve", request).await
    }

    /// 创建新 session。
    ///
    /// 使用 [`CreateSessionRequest`] 构建请求体，支持 template_name、
    /// workspace 和 agent override 参数。
    pub async fn create_session(
        &self,
        req: &CreateSessionRequest,
    ) -> Result<CreateSessionResponse, ApiClientError> {
        self.post_json("/api/session/create", req).await
    }

    /// 从磁盘恢复已有 session。
    pub async fn resume_session(
        &self,
        session_id: &str,
    ) -> Result<ResumeSessionResponse, ApiClientError> {
        self.resume_session_with_override(session_id, None).await
    }

    /// 从磁盘恢复已有 session，并应用 resume 覆盖（`AgentOverride` 子集）。
    ///
    /// 覆盖只应用 `model_id` / `effort` / `tools`——见
    /// [`ResumeSessionRequest`] 的字段说明。`agent` 为 `None` 时，请求省略该字段，
    /// 与 [`Self::resume_session`] 相同。
    pub async fn resume_session_with_override(
        &self,
        session_id: &str,
        agent: Option<&AgentOverride>,
    ) -> Result<ResumeSessionResponse, ApiClientError> {
        let body = ResumeSessionRequest {
            session_id: session_id.to_owned(),
            agent: agent.cloned(),
        };
        self.post_json("/api/session/resume", &body).await
    }

    /// 从指定 session 的指定消息处分叉出新 session。
    pub async fn fork_session(
        &self,
        source_session_id: &str,
        target_uuid: &str,
    ) -> Result<ForkSessionResponse, ApiClientError> {
        let body = ForkSessionRequest {
            source_session_id: source_session_id.to_owned(),
            target_uuid: target_uuid.to_owned(),
        };
        self.post_json("/api/session/fork", &body).await
    }

    // ============================================================
    // 订阅管理
    // ============================================================

    /// 订阅 session 事件。`client_id` 来自 WS 连接。
    pub async fn subscribe(&self, session_id: &str, client_id: &str) -> Result<(), ApiClientError> {
        self.subscribe_with(session_id, client_id, None, None).await
    }

    /// Subscribe to a session's live events without requesting its history snapshot.
    pub async fn subscribe_live(
        &self,
        session_id: &str,
        client_id: &str,
    ) -> Result<(), ApiClientError> {
        self.subscribe_with(session_id, client_id, Some(false), None)
            .await
    }

    /// 订阅 session 的**实时事件**（不带会话快照），且只要 `kinds` 这些 type。
    ///
    /// `kinds` 是事件 `type` 的白名单（网关 `EVENT_TYPES` 里的名字）；空切片 =
    /// 一条实时事件都不收（网关的 `[]` 语义——不是「全部」）。未知名字网关回 400，
    /// 不会被静默吞掉。
    ///
    /// 本方法**固定 `replay: false`**（不要会话快照）。要「完整快照 + 收窄增量」时
    /// 别在这里加参数糊过去：先扩签名或加一个带 `replay` 的平级方法——那是唯一
    /// 需要自己把 `session_history_refreshed` 写进 `kinds` 的调用形态。
    pub async fn subscribe_live_kinds(
        &self,
        session_id: &str,
        client_id: &str,
        kinds: &[&str],
    ) -> Result<(), ApiClientError> {
        self.subscribe_with(session_id, client_id, Some(false), Some(kinds))
            .await
    }

    /// Subscribe with an explicit replay preference or use the gateway default.
    pub async fn subscribe_with_replay(
        &self,
        session_id: &str,
        client_id: &str,
        replay: Option<bool>,
    ) -> Result<(), ApiClientError> {
        self.subscribe_with(session_id, client_id, replay, None)
            .await
    }

    /// 三个 `subscribe*` 的公共出口：`replay` / `kinds` 只在有值时进请求体
    /// （两者缺省都回到网关的老语义：完整快照 + 全部事件）。
    async fn subscribe_with(
        &self,
        session_id: &str,
        client_id: &str,
        replay: Option<bool>,
        kinds: Option<&[&str]>,
    ) -> Result<(), ApiClientError> {
        let body = SubscribeRequest {
            session_id: session_id.to_owned(),
            replay,
            kinds: kinds.map(|kinds| kinds.iter().map(|k| (*k).to_owned()).collect()),
        };
        self.post_json_with_client_id("/api/session/subscribe", &body, client_id)
            .await
    }

    /// 取消订阅 session 事件。
    pub async fn unsubscribe(
        &self,
        session_id: &str,
        client_id: &str,
    ) -> Result<(), ApiClientError> {
        let body = UnsubscribeRequest {
            session_id: session_id.to_owned(),
        };
        self.post_json_with_client_id("/api/session/unsubscribe", &body, client_id)
            .await
    }

    // ============================================================
    // 消息发送
    // ============================================================

    /// 向活跃 session 发送消息。
    ///
    /// `tool_call_id` — 回复 Ask 事件时传入其 tool_call_id，
    /// 定向 resolve 对应的 feedback waiter。
    ///
    /// `origin_session_id` — 谁发的（agent 的 shell 里就是 `WING_SESSION_ID`）。
    /// 只是**事实**：正文原样发送，后端把它落在消息上并在模型请求里表征。
    pub async fn send_message(
        &self,
        session_id: &str,
        content: &str,
        tool_call_id: Option<String>,
        origin_session_id: Option<String>,
    ) -> Result<SendMessageResponse, ApiClientError> {
        let body = SendMessageRequest {
            session_id: session_id.to_owned(),
            content: content.to_owned(),
            tool_call_id,
            origin_session_id,
            request_id: None,
            media: None,
        };
        self.send_message_request(&body).await
    }

    /// Send a typed message with optional media and an explicit correlation ID.
    pub async fn send_message_request(
        &self,
        request: &SendMessageRequest,
    ) -> Result<SendMessageResponse, ApiClientError> {
        self.post_json("/api/session/send", request).await
    }

    /// Browse the known home and working-directory roots of the gateway.
    pub async fn workspace_roots(&self) -> Result<Vec<WorkspaceRoot>, ApiClientError> {
        #[derive(serde::Deserialize)]
        struct Roots {
            roots: Vec<WorkspaceRoot>,
        }

        let request = self
            .http
            .get(format!("{}/api/workspace/roots", self.base_url));
        Ok(Self::send_json::<Roots>(request).await?.roots)
    }

    /// Check that an absolute path can be listed as a workspace directory.
    pub async fn check_workspace_directory(&self, path: &str) -> Result<String, ApiClientError> {
        #[derive(serde::Deserialize)]
        struct Directory {
            path: String,
        }

        let request = self
            .http
            .get(format!("{}/api/workspace/list", self.base_url))
            .query(&[("path", path), ("limit", "1")]);
        Ok(Self::send_json::<Directory>(request).await?.path)
    }

    // ============================================================
    // 媒体上传
    // ============================================================

    /// 上传媒体字节，返回存储引用（内容寻址：同字节重复上传幂等）。
    ///
    /// `POST /api/session/media?session_id=<sid>[&name=<n>]`，body 是**原始字节**
    /// （`application/octet-stream`，无 base64 / 无 multipart）。`name` 是展示名
    /// （basename），`None` ⇒ query 里不出现该键。
    ///
    /// 错误面与其它 RPC 一致：400（非图 / 超限）/ 404（会话不存在）走
    /// [`ApiClientError::Api`]。
    pub async fn upload_media(
        &self,
        session_id: &str,
        bytes: Vec<u8>,
        name: Option<&str>,
    ) -> Result<MediaRef, ApiClientError> {
        let mut query: Vec<(&str, &str)> = vec![("session_id", session_id)];
        if let Some(name) = name {
            query.push(("name", name));
        }
        let request = self
            .http
            .post(format!("{}{}", self.base_url, "/api/session/media"))
            .query(&query)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        let parsed: UploadMediaResponse = Self::send_json(request).await?;
        Ok(parsed.media)
    }

    /// 读取媒体对象的原始字节（图片预览的字节源）。
    ///
    /// 响应体有客户端上限（[`MAX_MEDIA_BODY_BYTES`]）：`Content-Length` 先看，其次流式累积，
    /// 超了立刻中止——远端（或中间层）可以无限流，缓冲不能跟着它长。
    ///
    /// `GET /api/session/media?session_id=<sid>&media_id=<id>`，响应是**原始字节**
    /// （非 JSON）。`media_id` 必须是 64 位小写 hex；非法 id 与对象不存在同价 404
    /// （网关不给探测反馈）。鉴权开启时请求头照常生效——这条通道给 TUI 画消息里的图
    /// 用，`?api_key=` 只服务带不了请求头的 `<img>`。
    ///
    /// 错误面与其它 RPC 一致（走 [`ApiClientError::Api`]）：404（`media not found` /
    /// 会话不存在 / 归档）。
    pub async fn read_media(
        &self,
        session_id: &str,
        media_id: &str,
    ) -> Result<Vec<u8>, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/media"))
            .query(&[("session_id", session_id), ("media_id", media_id)]);
        let mut resp = Self::send_checked(request).await?;
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_MEDIA_BODY_BYTES as u64)
        {
            return Err(ApiClientError::TooLarge {
                limit: MAX_MEDIA_BODY_BYTES,
            });
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if body.len() + chunk.len() > MAX_MEDIA_BODY_BYTES {
                return Err(ApiClientError::TooLarge {
                    limit: MAX_MEDIA_BODY_BYTES,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    // ============================================================
    // 查询
    // ============================================================

    /// 列出所有活跃 session。
    pub async fn list_sessions(&self) -> Result<SessionListResponse, ApiClientError> {
        self.list_sessions_with_parent(None).await
    }

    /// 列出 session，可选按父过滤：`Some(parent)` = 只保留该会话的**直接子**
    /// （后端 `?parent=` 子集过滤，与 `?status=` / `?tag=` 同款语义——结果是
    /// 全量列表的子序列）。
    ///
    /// 响应仍可能是全量（正确的超集：调用方按 `parent_session_id` 复核即可，
    /// `wing ps --parent` 就是这么做的）。
    pub async fn list_sessions_with_parent(
        &self,
        parent: Option<&str>,
    ) -> Result<SessionListResponse, ApiClientError> {
        let query: Vec<(&str, &str)> = parent.into_iter().map(|p| ("parent", p)).collect();
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/list"))
            .query(&query);
        Self::send_json(request).await
    }

    pub async fn subscribe_session_list(
        &self,
        client_id: &str,
        generation: u64,
        token: &str,
    ) -> Result<SessionListSnapshot, ApiClientError> {
        let req = self
            .http
            .post(format!("{}/api/session/list/subscribe", self.base_url))
            .header("X-Client-Id", client_id)
            .json(&serde_json::json!({ "generation": generation, "token": token }));
        Self::send_json(req).await
    }

    /// 获取指定 session 的完整状态。为保留原始读数，工具参数中无法无损往返的数字
    /// 以 `[number: 原文]` 字符串显示，不能将展示结果用于重新执行。
    pub async fn get_session(
        &self,
        session_id: &str,
    ) -> Result<SessionGetResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/get"))
            .query(&[("session_id", session_id)]);
        Self::send_session(request, Scope::Get).await
    }

    // ============================================================
    // Session 查询
    // ============================================================

    /// 获取 session 的运行时状态、模型、工具和用量。超出 i64 的累计值与网关一样饱和。
    pub async fn get_session_info(
        &self,
        session_id: &str,
    ) -> Result<SessionInfoResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/info"))
            .query(&[("session_id", session_id)]);
        Self::send_session(request, Scope::Info).await
    }

    /// 获取 session 的运行状态（轻量：4 个字段，给 1 Hz 状态轮询用）。
    ///
    /// 与 [`Self::get_session_info`] 同一套存在性语义（不在内存 → 404，归档 →
    /// 404 + `session_archived`），只是不重建完整快照。
    pub async fn get_session_status(
        &self,
        session_id: &str,
    ) -> Result<SessionStatusResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/status"))
            .query(&[("session_id", session_id)]);
        Self::send_json(request).await
    }

    /// 获取 session 的可回退/分叉消息节点列表。
    pub async fn get_branches(&self, session_id: &str) -> Result<BranchesResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/branches"))
            .query(&[("session_id", session_id)]);
        Self::send_json(request).await
    }

    /// 读取会话的 KV 前缀缓存账本报告（`forks` / `calls` 各最多 `limit` 条，新→旧）。
    ///
    /// 会话不存在 / 无账本同样是 200 + 空账本（契约）；其他错误原样作为
    /// [`ApiClientError`] 返回。
    pub async fn get_cache_report(
        &self,
        session_id: &str,
        limit: u32,
    ) -> Result<CacheReportResponse, ApiClientError> {
        let limit = limit.to_string();
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/cache"))
            .query(&[("session_id", session_id), ("limit", limit.as_str())]);
        Self::send_session(request, Scope::Cache).await
    }

    // ============================================================
    // 用量统计（GET /api/usage）
    // ============================================================

    /// 读取用量聚合报告（`query.group_by` 切维度；`day` 稠密、`origin` 恰两行）。
    ///
    /// 整条路径只读库：不水合会话、不发事件。错误语义：语义非法 400、未知会话 404、
    /// `limit` 越界 422、空数据永远 200。
    pub async fn get_usage(&self, query: &UsageQuery) -> Result<UsageResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/usage"))
            .query(&query.pairs());
        Self::send_json(request).await
    }

    // ============================================================
    // Session 更新
    // ============================================================

    /// 更新 session 状态（模型切换、agent 切换、标题设置、thinking/yolo 开关）。
    pub async fn update_session(
        &self,
        req: &UpdateSessionRequest,
    ) -> Result<UpdateSessionResponse, ApiClientError> {
        self.post_json("/api/session/update", req).await
    }

    /// 读取或原子增删 session 标签。
    ///
    /// `add` / `remove` 皆 `None` = 纯读取（返回当前标签，不做变更）；
    /// 两者同时给出时服务端一次原子应用（幂等）。不水合已逐出会话。
    pub async fn tag_session(
        &self,
        session_id: &str,
        add: Option<Vec<String>>,
        remove: Option<Vec<String>>,
    ) -> Result<TagSessionResponse, ApiClientError> {
        let body = TagSessionRequest {
            session_id: session_id.to_owned(),
            add,
            remove,
        };
        self.post_json("/api/session/tag", &body).await
    }

    // ============================================================
    // Session 操作
    // ============================================================

    /// 压缩 session 上下文。
    ///
    /// `instruction` 为可选的压缩侧重指令，附加到压缩 prompt；
    /// `None` 使用默认压缩策略。
    pub async fn compact_session(
        &self,
        session_id: &str,
        instruction: Option<&str>,
    ) -> Result<CompactResponse, ApiClientError> {
        let body = CompactRequest {
            session_id: session_id.to_owned(),
            instruction: instruction.map(str::to_owned),
        };
        Self::send_session(
            self.http
                .post(format!("{}/api/session/compact", self.base_url))
                .json(&body)
                .timeout(COMPACT_TIMEOUT),
            Scope::Compact,
        )
        .await
    }

    /// 旁路提问（`/btw`）：复用会话当前的请求前缀，只追加一条尾消息，做**一次**模型调用。
    ///
    /// 不进链、不改会话状态、不执行工具、不写 `metadata.usage`。`request_id` 由调用方
    /// 生成（与 WS 上的 `aside_*` 事件同一个值）；`None` 时省略这个键，让网关生成。
    pub async fn aside(
        &self,
        session_id: &str,
        content: &str,
        request_id: Option<&str>,
    ) -> Result<AsideResponse, ApiClientError> {
        let body = AsideRequest {
            session_id: session_id.to_owned(),
            content: content.to_owned(),
            request_id: request_id.map(str::to_owned),
        };
        Self::send_session(
            self.http
                .post(format!("{}/api/session/aside", self.base_url))
                .json(&body)
                .timeout(ASIDE_TIMEOUT),
            Scope::Aside,
        )
        .await
    }

    /// 中断 session 当前任务。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<OkResponse, ApiClientError> {
        let body = InterruptRequest {
            session_id: session_id.to_owned(),
        };
        self.post_json("/api/session/interrupt", &body).await
    }

    /// 逐出（release）session 内存态：只回收内存，磁盘状态不动。
    ///
    /// 忽略空闲时长（不为 TTL 等待），但不忽略钉住条件——忙碌 / 有待处理输入 /
    /// 被订阅 / 非持久后端的会话由网关以 409 拒绝（`ApiClientError` 带出原因）。
    pub async fn release_session(
        &self,
        session_id: &str,
    ) -> Result<ReleaseResponse, ApiClientError> {
        let body = ReleaseRequest {
            session_id: session_id.to_owned(),
        };
        self.post_json("/api/session/release", &body).await
    }

    // ============================================================
    // Session 归档（archive）
    // ============================================================

    /// 设置会话的归档状态（幂等）：true = 移入归档区、false = 移回 live 区。
    ///
    /// 归档区不参与列表与解析（冻结语义）：归档后的会话从 `/api/session/list`
    /// 消失，按其 id 的正常调用由网关以 404 + `error="session_archived"` 拒绝
    /// （用 [`ApiClientError::is_session_archived`] 区分于"真不存在"）。
    /// 钉住条件（忙碌 / 排队输入 / 被订阅 / 非归档后端）由网关以 409 拒绝。
    pub async fn archive_session(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<ArchiveResponse, ApiClientError> {
        let body = ArchiveRequest {
            session_id: session_id.to_owned(),
            archived,
        };
        self.post_json("/api/session/archive", &body).await
    }

    /// 列出归档区条目（读网关侧索引，不扫会话目录）。
    pub async fn list_archived(&self) -> Result<ArchivedSessionsResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/session/archive"));
        Self::send_json(request).await
    }

    /// 回退 session 到指定消息节点。
    pub async fn rewind_session(
        &self,
        session_id: &str,
        target_uuid: &str,
    ) -> Result<RewindResponse, ApiClientError> {
        let body = RewindRequest {
            session_id: session_id.to_owned(),
            target_uuid: target_uuid.to_owned(),
        };
        self.post_json("/api/session/rewind", &body).await
    }

    // ============================================================
    // 唤醒（wake）
    // ============================================================

    /// 注册一条唤醒触发器（`POST /api/wake/create`）。
    ///
    /// 校验失败（自指 / 非法 spec / times 组合）是 400，源或目标会话不可解析是 404——
    /// 错误文案直接用网关的 `detail`（它已经是可行动的）。
    pub async fn create_wake(
        &self,
        req: &WakeCreateRequest,
    ) -> Result<WakeCreateResponse, ApiClientError> {
        self.post_json("/api/wake/create", req).await
    }

    /// 列出唤醒触发器（`GET /api/wake/list`；`all=true` 含已终结的）。
    pub async fn list_wakes(&self, all: bool) -> Result<WakeListResponse, ApiClientError> {
        let query: Vec<(&str, &str)> = if all { vec![("all", "true")] } else { vec![] };
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/wake/list"))
            .query(&query);
        Self::send_json(request).await
    }

    /// 取消一条触发器（`POST /api/wake/cancel`）：`canceled=false` = 本来就已终结。
    pub async fn cancel_wake(&self, id: i64) -> Result<WakeCancelResponse, ApiClientError> {
        self.post_json("/api/wake/cancel", &WakeCancelRequest { id })
            .await
    }

    // ============================================================
    // 系统级操作
    // ============================================================

    /// 热重载全局配置。
    pub async fn reload_system(&self) -> Result<ReloadResponse, ApiClientError> {
        self.post_empty("/api/system/reload").await
    }

    // ============================================================
    // Settings（配置的设置目录 / 读写 / 预检）
    // ============================================================

    /// 取设置目录（catalog 树）：全量字段声明 + 约束 + 生效域。
    ///
    /// 纯静态，可长缓存；setup mode 下同样可用（它是修复配置的依据）。
    pub async fn settings_schema(&self) -> Result<SettingsSchemaResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/settings/schema"));
        Self::send_json(request).await
    }

    /// 读当前配置：稀疏文档（密文叶子 = `null`）+ 指纹 + 密文状态 + 问题。
    ///
    /// **回传契约**：密文的 `null` 必须原样带回 [`Self::settings_set`]（`null` = 保留磁盘现值；
    /// 丢掉键 = 清空密钥）。前端在 `values` 上做编辑，保存时发整份。
    /// 若数字或对象无法无损回传，返回带有修复提示的反序列化错误。
    pub async fn settings_get(&self) -> Result<SettingsGetResponse, ApiClientError> {
        self.read_settings(None).await
    }

    /// 仅供会拦截未修复布尔字段的设置编辑器使用。无法精确表示的无效布尔数字
    /// 以原文字符串展示，不能把舍入产生的 1 当成授权回传。
    pub async fn settings_get_for_repair(
        &self,
        catalog: &SettingNode,
    ) -> Result<SettingsGetResponse, ApiClientError> {
        self.read_settings(Some(catalog)).await
    }

    async fn read_settings(
        &self,
        repair_catalog: Option<&SettingNode>,
    ) -> Result<SettingsGetResponse, ApiClientError> {
        let request = self.http.get(format!("{}/api/settings/get", self.base_url));
        let response = Self::send_checked(request).await?;
        Ok(crate::settings::decode_settings(
            &response.bytes().await?,
            repair_catalog,
        )?)
    }

    /// 极简健康判定（启动路径的预检：`valid=false` ⇒ 网关处于 setup mode，走修复流程）。
    pub async fn settings_status(&self) -> Result<SettingsStatusResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/settings/status"));
        Self::send_json(request).await
    }

    /// 保存配置（全文档替换 + 乐观并发指纹）。
    ///
    /// **校验失败也是 `Ok`**：服务端返回 HTTP 200 + `ok=false` + `problems`，
    /// 因为"用户填的内容不合法"是业务结果而不是请求非法。`Err` 只对应协议级失败：
    /// 409 指纹不匹配（[`ApiClientError::is_conflict`]）/ 鉴权 / 写盘失败 / 网络。
    pub async fn settings_set(
        &self,
        req: &SettingsSetRequest,
    ) -> Result<SettingsSetResponse, ApiClientError> {
        self.post_json("/api/settings/set", req).await
    }

    // ============================================================
    // 系统级查询
    // ============================================================

    /// 获取可用命令列表。
    pub async fn get_commands(&self) -> Result<CommandsResponse, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{}", self.base_url, "/api/commands"));
        Self::send_json(request).await
    }

    /// 获取可用模型列表。
    pub async fn get_models(&self) -> Result<ModelsResponse, ApiClientError> {
        let request = self.http.get(format!("{}{}", self.base_url, "/api/models"));
        Self::send_json(request).await
    }

    /// 获取可用 agent 模板列表。
    pub async fn get_agents(&self) -> Result<AgentsResponse, ApiClientError> {
        let request = self.http.get(format!("{}{}", self.base_url, "/api/agents"));
        Self::send_json(request).await
    }

    /// 获取全局工具列表（含内置 + 远程）。
    pub async fn list_tools(&self) -> Result<ToolsListResponse, ApiClientError> {
        let request = self.http.get(format!("{}{}", self.base_url, "/api/tools"));
        Self::send_json(request).await
    }

    // ============================================================
    // Health
    // ============================================================

    /// 健康检查。
    pub async fn health(&self) -> Result<HealthResponse, ApiClientError> {
        let request = self.http.get(format!("{}{}", self.base_url, "/api/health"));
        Self::send_json(request).await
    }

    /// 优雅关闭 Gateway。
    pub async fn shutdown(&self) -> Result<(), ApiClientError> {
        let resp = self
            .http
            .post(format!("{}{}", self.base_url, "/api/shutdown"))
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(extract_api_error(resp).await);
        }
        Ok(())
    }

    // ============================================================
    // 远程工具注册
    // ============================================================

    /// 注册远程工具。`client_id` 经 X-Client-Id header 传递，指向已持有 WS 的 tool host。
    /// `host_id` 是工具引用的稳定命名空间，省略时沿用 `client_id`。
    pub async fn register_tools(
        &self,
        client_id: &str,
        host_id: Option<&str>,
        tools: Vec<RemoteToolSpec>,
    ) -> Result<RegisterToolsResponse, ApiClientError> {
        let body = RegisterToolsRequest {
            host_id: host_id.map(str::to_owned),
            tools,
        };
        let request = self
            .http
            .post(format!("{}{}", self.base_url, "/api/tools/register"))
            .header("X-Client-Id", client_id)
            .json(&body);
        Self::send_json(request).await
    }

    /// Create an explicit note. An ambiguous failure requires verification before retrying.
    pub async fn memory_create(
        &self,
        req: &MemoryCreateRequest,
    ) -> Result<MemoryReceipt, ApiClientError> {
        let request = self.memory_mutation(Method::POST, MEMORY_PATH).await?;
        let receipt: MemoryReceipt =
            Self::send_memory_write(request.json(req), StatusCode::CREATED).await?;
        check_memory_id(receipt.id, None)?;
        if receipt.source != MemorySource::Explicit {
            return Err(invalid_memory_response(
                "memory create must return an explicit note",
            ));
        }
        Ok(receipt)
    }

    /// List a page of memory summaries in time order.
    pub async fn memory_list(&self, req: &MemoryListRequest) -> Result<MemoryPage, ApiClientError> {
        self.memory_browse("/api/memory/list", req, req.offset)
            .await
    }

    /// Search for a page of memory summaries matching the text and filters.
    pub async fn memory_search(
        &self,
        req: &MemorySearchRequest,
    ) -> Result<MemoryPage, ApiClientError> {
        self.memory_browse("/api/memory/search", req, req.browse.offset)
            .await
    }

    async fn memory_browse(
        &self,
        path: &str,
        req: &impl serde::Serialize,
        offset: Option<i64>,
    ) -> Result<MemoryPage, ApiClientError> {
        let page: MemoryPage = self.post_json(path, req).await?;
        for hit in &page.items {
            check_memory_id(hit.receipt.id, None)?;
        }
        if let Some(next) = page.next_offset {
            let expected = i64::try_from(page.items.len())
                .ok()
                .and_then(|count| offset.unwrap_or_default().checked_add(count));
            if page.items.is_empty() || next <= 0 || Some(next) != expected {
                return Err(invalid_memory_response(
                    "invalid memory next_offset: expected the offset plus the item count on a nonempty page",
                ));
            }
        }
        Ok(page)
    }

    /// Read the full record for a memory ID.
    pub async fn memory_get(&self, id: i64) -> Result<MemoryDetail, ApiClientError> {
        let request = self
            .http
            .get(format!("{}{MEMORY_PATH}/{id}", self.base_url));
        let detail: MemoryDetail = Self::send_json(request).await?;
        check_memory_id(detail.receipt.id, Some(id))?;
        Ok(detail)
    }

    /// Replace the supplied fields of a note. Verify ambiguous failures before retrying.
    pub async fn memory_update(
        &self,
        id: i64,
        req: &MemoryUpdateRequest,
    ) -> Result<MemoryReceipt, ApiClientError> {
        let path = format!("{MEMORY_PATH}/{id}");
        let request = self.memory_mutation(Method::PATCH, &path).await?;
        let receipt: MemoryReceipt =
            Self::send_memory_write(request.json(req), StatusCode::OK).await?;
        check_memory_id(receipt.id, Some(id))?;
        if receipt.source == MemorySource::Trace {
            return Err(invalid_memory_response(
                "memory update must return an editable note",
            ));
        }
        Ok(receipt)
    }

    /// Delete one note by ID. Verify ambiguous failures before retrying.
    pub async fn memory_delete(&self, id: i64) -> Result<MemoryDeleteResponse, ApiClientError> {
        let path = format!("{MEMORY_PATH}/{id}");
        let request = self.memory_mutation(Method::DELETE, &path).await?;
        let deleted: MemoryDeleteResponse =
            Self::send_memory_write(request, StatusCode::OK).await?;
        check_memory_id(deleted.id, Some(id))?;
        Ok(deleted)
    }

    async fn send_memory_write<T: serde::de::DeserializeOwned>(
        request: RequestBuilder,
        expected: StatusCode,
    ) -> Result<T, ApiClientError> {
        let response = Self::send_checked(request).await?;
        let status = response.status();
        if status != expected {
            return Err(ApiClientError::UnexpectedStatus {
                status: status.as_u16(),
                expected: expected.as_u16(),
            });
        }
        Ok(response.json().await?)
    }

    async fn memory_mutation(
        &self,
        method: Method,
        path: &str,
    ) -> Result<RequestBuilder, ApiClientError> {
        let http = self
            .memory_writer
            .get_or_try_init(|| async { memory_writer_builder(self.auth_headers.clone()).build() })
            .await?;
        Ok(http.request(method, format!("{}{path}", self.base_url)))
    }

    // ============================================================
    // 内部 helper
    // ============================================================

    /// POST without body → deserialize JSON response。
    async fn post_empty<Resp: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Resp, ApiClientError> {
        let request = self.http.post(format!("{}{}", self.base_url, path));
        Self::send_json(request).await
    }

    /// POST JSON body → deserialize JSON response。
    async fn post_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
    ) -> Result<Resp, ApiClientError> {
        let request = self
            .http
            .post(format!("{}{}", self.base_url, path))
            .json(body);
        Self::send_json(request).await
    }

    /// POST JSON body with X-Client-Id header → discard response body。
    async fn post_json_with_client_id<Req: serde::Serialize>(
        &self,
        path: &str,
        body: &Req,
        client_id: &str,
    ) -> Result<(), ApiClientError> {
        let request = self
            .http
            .post(format!("{}{}", self.base_url, path))
            .header("X-Client-Id", client_id)
            .json(body);
        Self::send_checked(request).await?;
        Ok(())
    }

    async fn send_checked(request: RequestBuilder) -> Result<Response, ApiClientError> {
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(extract_api_error(response).await);
        }
        Ok(response)
    }

    async fn send_session<T: serde::de::DeserializeOwned>(
        request: RequestBuilder,
        scope: Scope,
    ) -> Result<T, ApiClientError> {
        let raw = Self::send_checked(request).await?.bytes().await?;
        let text =
            std::str::from_utf8(&raw).map_err(<serde_json::Error as serde::de::Error>::custom)?;
        Ok(session_json::decode(text, scope)?)
    }

    async fn send_json<T: serde::de::DeserializeOwned>(
        request: RequestBuilder,
    ) -> Result<T, ApiClientError> {
        Ok(Self::send_checked(request).await?.json().await?)
    }
}

fn check_memory_id(actual: i64, expected: Option<i64>) -> Result<(), ApiClientError> {
    if actual <= 0 || expected.is_some_and(|id| actual != id) {
        return Err(invalid_memory_response(
            "unexpected memory ID in the response",
        ));
    }
    Ok(())
}

fn invalid_memory_response(message: &str) -> ApiClientError {
    ApiClientError::Deserialize(serde::de::Error::custom(message))
}

fn gateway_http_builder(headers: HeaderMap) -> ClientBuilder {
    Client::builder()
        .timeout(DEFAULT_TIMEOUT)
        .default_headers(headers)
}

fn memory_writer_builder(headers: HeaderMap) -> ClientBuilder {
    gateway_http_builder(headers)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        // Hyper can retry an unsent request when a pooled connection closes.
        .pool_max_idle_per_host(0)
}

/// Build default headers with optional API key authentication.
///
/// Returns a `HeaderMap` containing `Authorization: Bearer <key>`
/// when `api_key` is `Some` and non-empty; otherwise an empty map.
fn build_auth_headers(api_key: Option<&str>) -> Result<HeaderMap, ApiClientError> {
    let mut headers = HeaderMap::new();
    if let Some(key) = api_key
        && !key.is_empty()
    {
        let mut value: reqwest::header::HeaderValue = format!("Bearer {key}").parse()?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_auth_headers_with_key() {
        let headers = build_auth_headers(Some("my-secret")).unwrap();
        assert_eq!(
            headers.get(AUTHORIZATION).unwrap().to_str().unwrap(),
            "Bearer my-secret"
        );
    }

    #[test]
    fn test_build_auth_headers_none() {
        let headers = build_auth_headers(None).unwrap();
        assert!(headers.get(AUTHORIZATION).is_none());
    }

    #[test]
    fn test_build_auth_headers_empty() {
        let headers = build_auth_headers(Some("")).unwrap();
        assert!(headers.get(AUTHORIZATION).is_none());
    }

    #[test]
    fn test_build_auth_headers_invalid_key() {
        // Control characters are invalid in HTTP header values.
        let result = build_auth_headers(Some("bad\nkey"));
        assert!(result.is_err());
    }

    #[test]
    fn test_client_new_with_key() {
        let client = GatewayClient::new("http://127.0.0.1:32523", Some("key"));
        assert!(client.is_ok());
    }

    #[test]
    fn test_client_new_without_key() {
        let client = GatewayClient::new("http://127.0.0.1:32523", None);
        assert!(client.is_ok());
    }

    #[test]
    fn test_client_localhost() {
        let client = GatewayClient::localhost(None);
        assert!(client.is_ok());
        assert_eq!(client.unwrap().base_url, "http://127.0.0.1:32523");
    }

    // Settings 端点 — 进程内假网关（手写 HTTP/1.1 应答，零新依赖）：L1 的真网关此刻还没
    // 实现这些端点，这是离线条件下唯一能验证 4 个端点路径 / 方法 / 认证头 / 请求体写对了的手段。

    /// 假网关收到的一条请求。
    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        authorization: Option<String>,
        content_type: Option<String>,
        client_id: Option<String>,
        body: String,
        /// 原始 body 字节：二进制上传（`upload_media`）在 `body` 里是有损的。
        body_raw: Vec<u8>,
    }

    /// 进程内假网关：`127.0.0.1:0` 临时端口，按路径回放预置的 `(status, body)`，记录全部请求。
    struct MockGateway {
        url: String,
        recorded: std::sync::Arc<std::sync::Mutex<Vec<Recorded>>>,
    }

    impl MockGateway {
        async fn start(routes: Vec<(&'static str, u16, &str)>) -> Self {
            Self::start_with_delay(routes, Duration::ZERO).await
        }

        async fn start_with_delay(routes: Vec<(&'static str, u16, &str)>, delay: Duration) -> Self {
            use tokio::io::AsyncReadExt;
            use tokio::io::AsyncWriteExt;

            let routes = std::sync::Arc::new(
                routes
                    .into_iter()
                    .map(|(path, status, body)| (path, status, body.to_owned()))
                    .collect::<Vec<_>>(),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = recorded.clone();

            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let routes = routes.clone();
                    let sink = sink.clone();
                    tokio::spawn(async move {
                        // 我们发出的请求都很小：读到空行拿到头，再按 Content-Length 收 body。
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let head_end = loop {
                            let Ok(n) = stream.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = find_head_end(&buf) {
                                break pos;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                        let body_start = head_end + 4;
                        let content_length = header_value(&head, "content-length")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let body_end = body_start + content_length;
                        while buf.len() < body_end {
                            let Ok(n) = stream.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }

                        let mut lines = head.split("\r\n");
                        let request_line = lines.next().unwrap_or_default();
                        let mut parts = request_line.split(' ');
                        let method = parts.next().unwrap_or_default().to_string();
                        let path = parts.next().unwrap_or_default().to_string();
                        sink.lock().unwrap().push(Recorded {
                            method,
                            path: path.clone(),
                            authorization: header_value(&head, "authorization"),
                            content_type: header_value(&head, "content-type"),
                            client_id: header_value(&head, "x-client-id"),
                            body: String::from_utf8_lossy(
                                &buf[body_start..body_end.min(buf.len())],
                            )
                            .to_string(),
                            body_raw: buf[body_start..body_end.min(buf.len())].to_vec(),
                        });

                        // 路由按**路径**匹配（查询串是参数，不参与路由）。
                        let route_path = path.split('?').next().unwrap_or("");
                        let (status, body) = routes
                            .iter()
                            .find(|(route, _, _)| *route == route_path)
                            .map(|(_, status, body)| (*status, body.as_str()))
                            .unwrap_or((404, r#"{"error":"not_found"}"#));
                        let response = format!(
                            "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{body}",
                            status_text(status),
                            body.len()
                        );
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.flush().await;
                        let _ = stream.shutdown().await;
                    });
                }
            });

            Self { url, recorded }
        }

        fn recorded(&self) -> Vec<Recorded> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn register_tools_preserves_connection_identity_and_optional_namespace() {
        let stub = MockGateway::start(vec![(
            "/api/tools/register",
            200,
            r#"{"ok":true,"registered":[]}"#,
        )])
        .await;
        let client = GatewayClient::new(&stub.url, None).unwrap();
        for namespace in [None, Some("stable")] {
            assert!(
                client
                    .register_tools("connection", namespace, Vec::new())
                    .await
                    .unwrap()
                    .ok
            );
        }
        let requests = stub.recorded();
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert_eq!(req.method, "POST");
            assert_eq!(req.client_id.as_deref(), Some("connection"));
        }
        assert_eq!(requests[0].body, r#"{"tools":[]}"#);
        let body: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(body, serde_json::json!({"host_id":"stable","tools":[]}));
    }

    #[tokio::test]
    async fn memory_create_times_out_without_replaying_the_post() {
        let stub =
            MockGateway::start_with_delay(vec![(MEMORY_PATH, 200, "")], Duration::from_secs(5))
                .await;
        let client = GatewayClient::new(&stub.url, Some("fixture-key")).unwrap();
        let writer = memory_writer_builder(client.auth_headers.clone())
            .timeout(Duration::from_millis(400))
            .build()
            .unwrap();
        client.memory_writer.set(writer).unwrap();
        let request = MemoryCreateRequest {
            summary: "fixture summary".into(),
            content: "fixture content".into(),
            origin: None,
        };

        let error = client.memory_create(&request).await.unwrap_err();
        assert!(matches!(&error, ApiClientError::Transport(error) if error.is_timeout()));
        assert!(error.memory_write_may_have_committed());
        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].path, MEMORY_PATH);
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer fixture-key")
        );
        assert_eq!(recorded[0].body, serde_json::to_string(&request).unwrap());
    }

    fn numeric_responses() -> std::collections::HashMap<String, String> {
        serde_json::from_str(include_str!("../tests/fixtures/session_numbers_wire.json")).unwrap()
    }

    async fn numeric_client(path: &'static str, body: &str) -> GatewayClient {
        let server = MockGateway::start(vec![(path, 200, body)]).await;
        GatewayClient::new(server.url, None).unwrap()
    }

    #[tokio::test]
    async fn numeric_history_keeps_tool_identity_and_following_messages() {
        let fixture = numeric_responses();
        let server = MockGateway::start(vec![
            ("/api/session/resume", 200, &fixture["resume"]),
            ("/api/session/get", 200, &fixture["get"]),
            ("/api/session/info", 200, &fixture["info"]),
        ])
        .await;
        let client = GatewayClient::new(server.url, None).unwrap();
        let resumed = client.resume_session("numbers").await.unwrap();
        assert_eq!(resumed.session_id, "numbers");
        let session = client.get_session(&resumed.session_id).await.unwrap();
        let info = client.get_session_info(&resumed.session_id).await.unwrap();
        assert_eq!(info.context_stats.message_count, 4);
        assert_eq!(info.usage.unwrap().prompt_tokens, i64::MAX);
        assert_eq!(session.session_id, "numbers");
        let messages = session.messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["content"], "before tool");
        let call = &messages[1]["tool_calls"][0];
        assert_eq!(call["id"], "call-numbers");
        assert_eq!(call["id"], messages[2]["tool_call_id"]);
        assert_eq!(messages[2]["content"], "retained result");
        assert_eq!(messages[3]["content"], "after tool");
        let args = &call["arguments"];
        assert_eq!(args["path"], "1e400");
        assert_eq!(args["count"], 42);
        assert_eq!(args["scale"], 0.125);
        assert_eq!(args["precise"], "[number: 0.12345678901234567890123456789]");
        assert_eq!(args["signed"], i64::MIN);
        assert_eq!(args["usage"]["content"], "quoted \"1e-500\"");
        assert_eq!(args["usage"]["prompt_tokens"], "[number: 1e500]");
        assert_eq!(args["nested"][4], 1_u64 << 63);
        for (index, token) in [
            (0, "1e400"),
            (1, "1e-500"),
            (2, "1.00000000000000001"),
            (3, "-1e400"),
            (5, "18446744073709551616"),
            (6, "-9223372036854775809"),
            (7, "9223372036854775808.0"),
            (8, "9007199254740993.0"),
        ] {
            assert_eq!(args["nested"][index], format!("[number: {token}]"));
        }
    }

    #[tokio::test]
    async fn numeric_session_ledger_survives_cold_resume() {
        let fixture = numeric_responses();
        for (key, session, completion) in [
            ("info", "numbers", 17),
            ("info_power", "power", 17),
            ("info_exponent", "exponent", i64::MIN),
        ] {
            let client = numeric_client("/api/session/info", &fixture[key]).await;
            let info = client.get_session_info(session).await.unwrap();
            assert_eq!(info.session_name.as_deref(), Some(session));
            let usage = info.usage.unwrap();
            assert_eq!(usage.prompt_tokens, i64::MAX);
            assert_eq!(usage.completion_tokens, completion);
            assert_eq!(usage.cached_tokens, 9_007_199_254_740_993);
            assert_eq!(usage.llm_calls, i64::MIN);
            assert_eq!(usage.turns, 14);
            assert_eq!(usage.llm_time_ms, i64::MAX);
            assert_eq!(usage.tool_time_ms, 1);
        }
    }

    #[tokio::test]
    async fn numeric_projection_rejects_malformed_counters_and_unrelated_overflow() {
        let fixture = numeric_responses();
        let info = &fixture["info"];
        for invalid in [
            "null",
            "true",
            "[]",
            "{}",
            r#""1e500""#,
            "1.25",
            "1e-500",
            "1.00000000000000001",
            "9223372036854775808.1",
            "-9223372036854775809.1",
            "1e+",
            "01",
        ] {
            let body = info.replace("\"turns\":14", &format!("\"turns\":{invalid}"));
            let client = numeric_client("/api/session/info", &body).await;
            assert!(
                client.get_session_info("numbers").await.is_err(),
                "{invalid}"
            );
        }
        let body = info.replace(
            "\"message_count\":4",
            "\"message_count\":9223372036854775808",
        );
        let client = numeric_client("/api/session/info", &body).await;
        assert!(client.get_session_info("numbers").await.is_err());
        let body = fixture["cache"].replace(
            "\"prompt\":9223372036854775807",
            "\"prompt\":9223372036854775808",
        );
        let client = numeric_client("/api/session/cache", &body).await;
        assert!(client.get_cache_report("numbers", 20).await.is_err());
    }

    #[tokio::test]
    async fn numeric_history_handles_escaped_keys_without_rewriting_strings() {
        let fixture = numeric_responses();
        let get = fixture["get"].replace("arguments", r"argum\u0065nts");
        let client = numeric_client("/api/session/get", &get).await;
        let response = client.get_session("numbers").await.unwrap();
        let args = &response.messages[1]["tool_calls"][0]["arguments"];
        assert_eq!(args["nested"][0], "[number: 1e400]");
        assert_eq!(args["path"], "1e400");
        let malformed = get.replace("1e400,", "1e400 ");
        let client = numeric_client("/api/session/get", &malformed).await;
        assert!(client.get_session("numbers").await.is_err());
    }

    #[tokio::test]
    async fn numeric_aside_preserves_answer_and_other_counts() {
        let fixture = numeric_responses();
        let client = numeric_client("/api/session/aside", &fixture["aside"]).await;
        let aside = client
            .aside("numbers", "question", Some("numbers-aside"))
            .await
            .unwrap();
        assert_eq!(aside.content, "large counts");
        assert_eq!(
            (
                aside.usage.prompt_tokens,
                aside.usage.completion_tokens,
                aside.usage.cached_tokens
            ),
            (0, 0, 19)
        );
    }

    #[tokio::test]
    async fn numeric_compaction_keeps_the_confirmation() {
        let fixture = numeric_responses();
        let client = numeric_client("/api/session/compact", &fixture["compact"]).await;
        let compact = client.compact_session("numbers", None).await.unwrap();
        assert!(compact.ok);
        assert_eq!((compact.original_tokens, compact.compressed_tokens), (0, 0));
    }

    #[tokio::test]
    async fn numeric_cache_aggregate_keeps_individual_calls() {
        let fixture = numeric_responses();
        let client = numeric_client("/api/session/cache", &fixture["cache"]).await;
        let report = client.get_cache_report("numbers", 20).await.unwrap();
        assert_eq!(report.summary.prompt_tokens, i64::MAX);
        assert_eq!(report.summary.cached_tokens, i64::MAX);
        assert_eq!(report.summary.expected_tokens, i64::MAX);
        assert_eq!(report.calls.len(), 2);
        assert_eq!(report.calls[0].prompt, i64::MAX);
    }

    #[tokio::test]
    async fn draft_v2_uses_shared_authenticated_http_and_preserves_false_and_media() {
        use serde_json::{Value, json};
        let go: Value =
            serde_json::from_str(include_str!("../tests/fixtures/draft_requests_v2.json")).unwrap();
        for (fixture, resolved_body) in [
            (
                &go,
                include_str!("../tests/fixtures/resolved_agent_v2.json"),
            ),
            (
                &serde_json::from_str(include_str!(
                    "../tests/fixtures/v010/draft_requests_v2.json"
                ))
                .unwrap(),
                include_str!("../tests/fixtures/v010/resolved_agent_v2.json"),
            ),
        ] {
            let stub = MockGateway::start(vec![
                ("/api/agent/resolve", 200, resolved_body),
                (
                    "/api/session/create",
                    200,
                    &go["created_override"].to_string(),
                ),
                ("/api/session/subscribe", 200, ""),
                ("/api/session/send", 200, &go["sent"].to_string()),
            ])
            .await;
            let client = GatewayClient::new(stub.url.clone(), Some("fixture-key")).unwrap();
            for key in ["resolve_baseline", "resolve_override"] {
                let request = serde_json::from_value(fixture[key].clone()).unwrap();
                let resolved = client.resolve_agent(&request).await.unwrap();
                assert_eq!(
                    serde_json::to_value(resolved).unwrap(),
                    serde_json::from_str::<Value>(resolved_body).unwrap()
                );
            }
            for key in ["create_baseline", "create_override"] {
                let request = serde_json::from_value(fixture[key].clone()).unwrap();
                assert_eq!(
                    client.create_session(&request).await.unwrap().session_id,
                    "fixture-session"
                );
            }
            client
                .subscribe_with_replay("fixture-session", "fixture-client", Some(true))
                .await
                .unwrap();
            let request = serde_json::from_value(fixture["send"].clone()).unwrap();
            assert_eq!(
                client
                    .send_message_request(&request)
                    .await
                    .unwrap()
                    .request_id,
                "fixture-request"
            );

            let requests = stub.recorded();
            assert!(
                requests
                    .iter()
                    .all(|request| request.authorization.as_deref() == Some("Bearer fixture-key"))
            );
            assert_eq!(
                requests
                    .iter()
                    .map(|request| request.path.as_str())
                    .collect::<Vec<_>>(),
                [
                    "/api/agent/resolve",
                    "/api/agent/resolve",
                    "/api/session/create",
                    "/api/session/create",
                    "/api/session/subscribe",
                    "/api/session/send",
                ]
            );
            let bodies: Vec<Value> = requests
                .iter()
                .map(|request| serde_json::from_str(&request.body).unwrap())
                .collect();
            assert_eq!(
                bodies,
                [
                    json!({}),
                    fixture["resolve_override"].clone(),
                    json!({}),
                    fixture["create_override"].clone(),
                    json!({"session_id":"fixture-session","replay":true}),
                    fixture["send"].clone()
                ]
            );
            assert_eq!(requests[4].client_id.as_deref(), Some("fixture-client"));
        }
    }

    /// `/api/health` 的 gzip 版响应体（`gzip -9 -n` 自
    /// `{"service":"wing-gateway","status":"ok","version":"dev","uptime":1}`）。
    ///
    /// 手写字节而不是在测试里压：`flate2` 不是 `wing-api-client` 的依赖，为一条
    /// 测试引它不划算。
    const GZIPPED_HEALTH: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0x2a, 0x4e, 0x2d,
        0x2a, 0xcb, 0x4c, 0x4e, 0x55, 0xb2, 0x52, 0x2a, 0xcf, 0xcc, 0x4b, 0xd7, 0x4d, 0x4f, 0x2c,
        0x49, 0x2d, 0x4f, 0xac, 0x54, 0xd2, 0x51, 0x2a, 0x2e, 0x49, 0x2c, 0x29, 0x2d, 0x06, 0x8a,
        0xe7, 0x67, 0x03, 0x79, 0x65, 0xa9, 0x45, 0xc5, 0x99, 0xf9, 0x79, 0x40, 0x6e, 0x4a, 0x6a,
        0x19, 0x90, 0x5f, 0x5a, 0x50, 0x92, 0x99, 0x0b, 0xd4, 0x65, 0x58, 0x0b, 0x00, 0xc0, 0xae,
        0xf3, 0x10, 0x43, 0x00, 0x00, 0x00,
    ];

    /// 网关按 `Accept-Encoding` 协商 gzip（`GZipMiddleware`）——`Cargo.toml` 里
    /// reqwest 的 `gzip` feature 一开，客户端自动带 `accept-encoding: gzip` 并透明
    /// 解码响应体。关掉它这里会拿到 gzip 原始字节 → 反序列化直接失败（网关不协商
    /// 就回明文，"客户端不协商，网关压了也白压"的那一半）。
    #[tokio::test]
    async fn negotiates_and_decodes_gzip_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if n == 0 || find_head_end(&buf).is_some() {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let mut response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                GZIPPED_HEALTH.len()
            )
            .into_bytes();
            response.extend_from_slice(GZIPPED_HEALTH);
            stream.write_all(&response).await.unwrap();
            stream.shutdown().await.unwrap();
            head
        });

        let client = GatewayClient::new(base_url, None).unwrap();
        let health = client.health().await.unwrap();
        assert_eq!(
            (health.service.as_str(), health.status.as_str()),
            ("wing-gateway", "ok")
        );
        assert_eq!((health.version.as_str(), health.uptime), ("dev", 1));

        let head = server.await.unwrap();
        assert_eq!(
            header_value(&head, "accept-encoding").as_deref(),
            Some("gzip")
        );
    }

    /// `GET /api/session/status` 的线形状：路径 / 查询串 / 认证头 + 解码。
    ///
    /// 这是 `wing wait` 每秒打一次的端点。路径或查询串写错时网关回 404，而 wait
    /// 的轮询把 `Err` 当"会话不在内存"跳过——所以参数拼错在生产里是**静默空转**
    /// （e2e 的端点计数器只能证明"打的是哪个路径"，打对了查询串证明不了）。
    #[tokio::test]
    async fn get_session_status_asks_the_light_endpoint_and_decodes_it() {
        const BODY: &str = r#"{"session_id":"20260102-030405-a1b2c3d4","status":"idle","last_turn_end":"2026-01-02T05:06:07.123456","last_turn_subtype":"error_during_execution"}"#;
        let stub = MockGateway::start(vec![("/api/session/status", 200, BODY)]).await;
        let client = GatewayClient::new(stub.url.clone(), Some("fixture-key")).unwrap();

        let status = client
            .get_session_status("20260102-030405-a1b2c3d4")
            .await
            .unwrap();
        assert_eq!(status.session_id, "20260102-030405-a1b2c3d4");
        assert_eq!(status.status, "idle");
        assert_eq!(
            status.last_turn_end.as_deref(),
            Some("2026-01-02T05:06:07.123456")
        );
        assert_eq!(
            status.last_turn_subtype.as_deref(),
            Some("error_during_execution")
        );

        let requests = stub.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].path,
            "/api/session/status?session_id=20260102-030405-a1b2c3d4"
        );
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer fixture-key")
        );
    }

    /// 会话不在内存（或被逐出）都是 404：原样交回 `is_not_found()`。
    ///
    /// `wing wait` 的**初始检查**据此把那枚会话判成失败（`exit 1`，不重试）；
    /// 1 Hz 兜底轮询臂则把 `Err` 跳过继续轮询（它没有更早的收场时机——这正是
    /// 那两个 1,120 次 404 的形状），所以两个调用点读的是同一个错误。
    #[tokio::test]
    async fn get_session_status_surfaces_a_404_as_not_found() {
        // 未声明任何路由 → 404（模拟不在内存的会话）。
        let stub = MockGateway::start(vec![]).await;
        let client = GatewayClient::new(stub.url.clone(), None).unwrap();
        let error = client.get_session_status("ghost").await.unwrap_err();
        assert!(error.is_not_found(), "{error}");
    }

    fn find_head_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn header_value(head: &str, name: &str) -> Option<String> {
        head.split("\r\n").skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    fn status_text(status: u16) -> &'static str {
        match status {
            200 => "OK",
            409 => "Conflict",
            503 => "Service Unavailable",
            _ => "Error",
        }
    }

    #[tokio::test]
    async fn settings_status_preserves_preflight_error_classification() {
        for (status, body) in [
            (404, r#"{"error":"not_found"}"#),
            (503, r#"{"error":"setup_mode"}"#),
            (200, "{}"),
        ] {
            let server = MockGateway::start(vec![("/api/settings/status", status, body)]).await;
            let client = GatewayClient::new(&server.url, None).unwrap();
            let error = client.settings_status().await.unwrap_err();
            match status {
                404 => assert!(error.is_not_found(), "unexpected error: {error:?}"),
                503 => assert!(error.is_setup_mode(), "unexpected error: {error:?}"),
                _ => assert!(
                    matches!(&error, ApiClientError::Transport(error) if error.is_decode()),
                    "unexpected error: {error:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn response_status_and_body_are_handled_by_endpoint_contract() {
        let server = MockGateway::start(vec![
            ("/api/session/subscribe", 204, ""),
            ("/api/session/unsubscribe", 204, ""),
            ("/api/shutdown", 204, ""),
            ("/api/health", 204, ""),
            ("/api/session/list", 302, "missing redirect location"),
        ])
        .await;
        let client = GatewayClient::new(&server.url, None).unwrap();
        client.subscribe("s1", "ws-1").await.unwrap();
        client.subscribe_live("s1", "ws-1").await.unwrap();
        client
            .subscribe_live_kinds("s1", "ws-1", &["turn_result"])
            .await
            .unwrap();
        // A multi-element whitelist (`wing wait` asks for `turn_result` + `ask`: the turn closed, or it cannot
        // close). Same shape, one more entry — the assertion above pins "what it is given is what it sends", this
        // one pins that the list itself is not reordered or truncated.
        client
            .subscribe_live_kinds("s1", "ws-1", &["turn_result", "ask"])
            .await
            .unwrap();
        client.unsubscribe("s1", "ws-1").await.unwrap();
        client.shutdown().await.unwrap();
        assert!(matches!(
            client.health().await,
            Err(ApiClientError::Transport(error)) if error.is_decode()
        ));
        assert!(matches!(
            client.list_sessions().await,
            Err(ApiClientError::Api { status: 302, detail, body: None })
                if detail == "missing redirect location"
        ));

        let requests = server.recorded();
        for (request, (path, body)) in requests[..5].iter().zip([
            ("/api/session/subscribe", r#"{"session_id":"s1"}"#),
            (
                "/api/session/subscribe",
                r#"{"session_id":"s1","replay":false}"#,
            ),
            // `kinds` 仅在指定时发送。网关在 `gateway/internal/httpapi/session.go` 解码，
            // `gateway/internal/session/subscription.go` 校验事件名。
            (
                "/api/session/subscribe",
                r#"{"session_id":"s1","replay":false,"kinds":["turn_result"]}"#,
            ),
            (
                "/api/session/subscribe",
                r#"{"session_id":"s1","replay":false,"kinds":["turn_result","ask"]}"#,
            ),
            ("/api/session/unsubscribe", r#"{"session_id":"s1"}"#),
        ]) {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, path);
            assert_eq!(request.client_id.as_deref(), Some("ws-1"));
            assert_eq!(request.body, body);
        }
    }

    const SCHEMA_BODY: &str = r#"{"version":"0.4.1","config_path":"/tmp/config.yaml",
        "groups":[],
        "root":{"key":"config","path":"config","title":"Wing","doc":"d","kind":"object"}}"#;
    const GET_BODY: &str = r#"{"values":{"gateway":{"port":32523}},"secrets":{},
        "fingerprint":"sha256:abc","problems":[],"setup_mode":false,
        "initial_template":false,"config_path":"/tmp/config.yaml"}"#;
    const STATUS_BODY: &str = r#"{"valid":false,"setup_mode":true,
        "problems":[{"path":"providers","kind":"empty_list","message":"providers 不得为空"}],
        "fingerprint":null}"#;
    const SET_REFUSED_BODY: &str = r#"{"ok":false,"fingerprint":"sha256:abc",
        "problems":[{"path":"providers[0].api_key","kind":"missing_required",
        "message":"必填","hint":"在面板里填一个密钥"}],"changed":[],"restart_required":[],
        "warnings":[]}"#;
    const SET_OK_BODY: &str = r#"{"ok":true,"fingerprint":"sha256:fff",
        "setup_mode_exited":true,"backup_path":"/tmp/config.yaml.bak","warnings":[]}"#;

    fn settings_body_with_options(options: &str) -> String {
        GET_BODY.replace(
            r#""gateway":{"port":32523}"#,
            &format!(r#""providers":[{{"extra_body":{options}}}]"#),
        )
    }

    #[tokio::test]
    async fn settings_get_rejects_lossy_documents_before_an_unrelated_save() {
        for options in [
            r#"{"rate":0.12345678901234567890123456789}"#,
            r#"{"schema":[1.0e-500]}"#,
            r#"{"x":1e400}"#,
            r#"{"$serde_json::private::RawValue":"true"}"#,
            r#"{"$serde_json::private::Number":"1"}"#,
        ] {
            let body = settings_body_with_options(options);
            let server = MockGateway::start(vec![("/api/settings/get", 200, &body)]).await;
            let client = GatewayClient::new(server.url.clone(), None).unwrap();
            let error = client.settings_get().await.unwrap_err();
            assert!(error.to_string().contains("直接编辑 config.yaml"));
            assert_eq!(server.recorded().len(), 1);
        }
    }

    #[tokio::test]
    async fn settings_get_only_allows_targeted_boolean_repair() {
        let mut root = serde_json::from_str::<SettingsSchemaResponse>(SCHEMA_BODY)
            .unwrap()
            .root;
        root.children.push(SettingNode {
            key: "yolo".into(),
            path: "yolo".into(),
            kind: SettingKind::Bool,
            ..root.clone()
        });
        let mut doc: SettingsGetResponse = serde_json::from_str(GET_BODY).unwrap();
        doc.problems.push(SettingProblem {
            kind: "invalid_value".into(),
            path: Some("yolo".into()),
            message: "invalid boolean".into(),
            hint: None,
        });
        let number = "1.00000000000000001";
        for other in ["0.125", number] {
            doc.values = serde_json::json!({"yolo":"bad", "extra_body":{"yolo":"other"}});
            let body = serde_json::to_string(&doc)
                .unwrap()
                .replace(r#""bad""#, number)
                .replace(r#""other""#, other);
            let server = MockGateway::start(vec![("/api/settings/get", 200, &body)]).await;
            let client = GatewayClient::new(server.url.clone(), None).unwrap();
            assert!(client.settings_get().await.is_err());
            let repair = client.settings_get_for_repair(&root).await;
            if other == number {
                assert!(repair.is_err());
            } else {
                let state = repair.unwrap();
                assert_eq!(state.values["yolo"], number);
                assert_eq!(state.problems, doc.problems);
            }
        }
    }

    #[tokio::test]
    async fn settings_get_set_preserves_nested_key_order_and_numbers() {
        let options = r#"{"schema":[{"z":0.125,"a":9007199254740993}],"x":-0.0}"#;
        let body = settings_body_with_options(options);
        let server = MockGateway::start(vec![
            ("/api/settings/get", 200, &body),
            ("/api/settings/set", 200, SET_OK_BODY),
        ])
        .await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();
        let mut doc = client.settings_get().await.unwrap();
        doc.values["steer"] = false.into();
        let saved = client
            .settings_set(&SettingsSetRequest {
                base: Some(doc.fingerprint),
                document: doc.values,
            })
            .await
            .unwrap();
        assert!(saved.ok);
        assert!(server.recorded()[1].body.contains(options));
    }

    #[tokio::test]
    async fn settings_endpoints_hit_the_frozen_paths_and_bodies() {
        let server = MockGateway::start(vec![
            ("/api/settings/schema", 200, SCHEMA_BODY),
            ("/api/settings/get", 200, GET_BODY),
            ("/api/settings/status", 200, STATUS_BODY),
            ("/api/settings/set", 200, SET_REFUSED_BODY),
        ])
        .await;
        let client = GatewayClient::new(server.url.clone(), Some("secret-key")).unwrap();

        let schema = client.settings_schema().await.unwrap();
        assert_eq!(schema.version, "0.4.1");
        assert_eq!(schema.root.key, "config");
        assert_eq!(
            schema.root.path, "config",
            "P2：根的 key 与 path 都是 config"
        );

        let get = client.settings_get().await.unwrap();
        assert_eq!(get.fingerprint, "sha256:abc");
        assert_eq!(get.values["gateway"]["port"], serde_json::json!(32523));

        let status = client.settings_status().await.unwrap();
        assert!(!status.valid && status.setup_mode);
        assert_eq!(status.problems.len(), 1);

        let set = client
            .settings_set(&SettingsSetRequest {
                base: Some("sha256:abc".into()),
                document: serde_json::json!({"gateway": {"port": 32523}}),
            })
            .await
            .unwrap();
        // 校验失败是 HTTP 200 + ok=false + problems（不是 4xx）
        assert!(!set.ok);
        assert_eq!(
            set.problems[0].path.as_deref(),
            Some("providers[0].api_key")
        );

        let recorded = server.recorded();
        let seen: Vec<(&str, &str)> = recorded
            .iter()
            .map(|req| (req.method.as_str(), req.path.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("GET", "/api/settings/schema"),
                ("GET", "/api/settings/get"),
                ("GET", "/api/settings/status"),
                ("POST", "/api/settings/set"),
            ]
        );
        assert_eq!(
            recorded[3].body,
            r#"{"base":"sha256:abc","document":{"gateway":{"port":32523}}}"#
        );
        for req in &recorded {
            assert_eq!(req.authorization.as_deref(), Some("Bearer secret-key"));
        }
    }

    #[tokio::test]
    async fn settings_set_serializes_base_null_explicitly() {
        let server = MockGateway::start(vec![("/api/settings/set", 200, SET_OK_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client
            .settings_set(&SettingsSetRequest {
                base: None,
                document: serde_json::json!({}),
            })
            .await
            .unwrap();
        assert!(resp.ok && resp.setup_mode_exited);
        assert_eq!(resp.backup_path.as_deref(), Some("/tmp/config.yaml.bak"));
        // 协议的 `base: str | None` 没有默认值：省键会被判 422，必须显式写 null
        assert_eq!(server.recorded()[0].body, r#"{"base":null,"document":{}}"#);
    }

    #[tokio::test]
    async fn setup_mode_and_conflict_are_recognized_off_the_wire() {
        // setup mode 下非 settings 端点被守门中间件挡成 503 + error=setup_mode
        // （断在 create_session 上是真实路径：TUI/stdio 的预检之外，run/wait 也会撞到）。
        let setup = MockGateway::start(vec![(
            "/api/session/create",
            503,
            r#"{"error":"setup_mode","detail":"providers 不得为空"}"#,
        )])
        .await;
        let client = GatewayClient::new(setup.url.clone(), None).unwrap();
        let err = client
            .create_session(&CreateSessionRequest::default())
            .await
            .unwrap_err();
        assert!(err.is_setup_mode(), "{err}");
        assert!(!err.is_conflict());
        assert!(err.to_string().contains("503"), "错误文案带状态码：{err}");

        // 指纹不匹配 = 409（协议级失败）
        let conflict = MockGateway::start(vec![(
            "/api/settings/set",
            409,
            r#"{"error":"fingerprint_mismatch","detail":"配置已被其它客户端修改"}"#,
        )])
        .await;
        let client = GatewayClient::new(conflict.url.clone(), None).unwrap();
        let err = client
            .settings_set(&SettingsSetRequest {
                base: Some("sha256:stale".into()),
                document: serde_json::json!({}),
            })
            .await
            .unwrap_err();
        assert!(err.is_conflict(), "{err}");
        assert!(!err.is_setup_mode());
    }

    // ============================================================
    // 媒体上传（POST /api/session/media）— 冻结契约 #2
    // ============================================================

    const MEDIA_BODY: &str = r#"{"ok":true,"media":{"id":"ab12","mime":"image/jpeg",
        "bytes":5,"width":2,"height":1,"name":"shot.jpg"}}"#;

    /// 字节直出端点的响应体：只要不是 JSON 就是有意义的样本（真网关回的是图片字节）。
    const RAW_MEDIA_BODY: &str = "\u{89}PNG\r\n\u{1a}\n not-json bytes";

    #[tokio::test]
    async fn upload_media_posts_raw_bytes_and_parses_the_reference() {
        let server = MockGateway::start(vec![("/api/session/media", 200, MEDIA_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), Some("secret-key")).unwrap();

        let bytes = vec![0xFF, 0xD8, 0xFF, 0x00, 0xFE];
        let media = client
            .upload_media("sid-1", bytes.clone(), Some("shot.jpg"))
            .await
            .unwrap();
        assert_eq!(media.id, "ab12");
        assert_eq!(media.mime, "image/jpeg");
        assert_eq!((media.bytes, media.width, media.height), (5, 2, 1));
        assert_eq!(media.name.as_deref(), Some("shot.jpg"));

        let recorded = server.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(
            recorded[0].path, "/api/session/media?session_id=sid-1&name=shot.jpg",
            "query 参数（不是 body / 不是路径段）"
        );
        assert_eq!(
            recorded[0].body_raw, bytes,
            "原始字节：无 base64、无 multipart"
        );
        assert_eq!(
            recorded[0].content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer secret-key")
        );
    }

    // ============================================================
    // 唤醒（/api/wake/*）
    // ============================================================

    const WAKE_INFO_BODY: &str = r#"{"wake":{"id":7,"kind":"session",
        "target_session_id":"parent","source_session_id":"child",
        "on_events":"done,ask","spec":null,"prompt":null,"state":"active",
        "fire_count":0,"last_fire_at":null,"last_error":null,
        "created_at":"2026-03-01T09:00:00","next_fire_at":null}}"#;

    #[tokio::test]
    async fn create_wake_posts_only_the_fields_that_are_set() {
        let server = MockGateway::start(vec![("/api/wake/create", 200, WAKE_INFO_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client
            .create_wake(&WakeCreateRequest {
                kind: "session".into(),
                target_session_id: "parent".into(),
                source_session_id: Some("child".into()),
                on_events: None,
                spec: None,
                prompt: None,
                times: None,
                cycle_guard: None,
            })
            .await
            .unwrap();
        assert_eq!(resp.wake.id, 7);
        assert_eq!(resp.wake.state, "active");
        assert_eq!(resp.wake.source_session_id.as_deref(), Some("child"));
        assert_eq!(resp.wake.created_at.as_deref(), Some("2026-03-01T09:00:00"));

        let recorded = server.recorded();
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].path, "/api/wake/create");
        let body: serde_json::Value = serde_json::from_str(&recorded[0].body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "kind": "session",
                "target_session_id": "parent",
                "source_session_id": "child",
            }),
            "没设的字段不上 wire（缺省值由网关补齐）"
        );
    }

    #[tokio::test]
    async fn create_wake_carries_the_cycle_guard_when_set() {
        let server = MockGateway::start(vec![("/api/wake/create", 200, WAKE_INFO_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        client
            .create_wake(&WakeCreateRequest {
                kind: "session".into(),
                target_session_id: "parent".into(),
                source_session_id: Some("child".into()),
                on_events: None,
                spec: None,
                prompt: None,
                times: None,
                cycle_guard: Some(true),
            })
            .await
            .unwrap();

        let recorded = server.recorded();
        let body: serde_json::Value = serde_json::from_str(&recorded[0].body).unwrap();
        assert_eq!(
            body["cycle_guard"], true,
            "指向自己的登记的防环旗标要上 wire"
        );
    }

    #[tokio::test]
    async fn list_wakes_sends_the_all_flag_only_when_asked() {
        let server = MockGateway::start(vec![(
            "/api/wake/list",
            200,
            r#"{"wakes":[{"id":1,"kind":"timer","target_session_id":"p","on_events":"done,ask","state":"active","fire_count":2}]}"#,
        )])
        .await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let active = client.list_wakes(false).await.unwrap();
        assert_eq!(active.wakes.len(), 1);
        assert_eq!(active.wakes[0].fire_count, 2);
        assert_eq!(active.wakes[0].spec, None);

        let everything = client.list_wakes(true).await.unwrap();
        assert_eq!(everything.wakes[0].kind, "timer");

        let recorded = server.recorded();
        assert_eq!(recorded[0].path, "/api/wake/list");
        assert_eq!(recorded[1].path, "/api/wake/list?all=true");
    }

    #[tokio::test]
    async fn cancel_wake_posts_the_id_and_parses_the_verdict() {
        let server = MockGateway::start(vec![(
            "/api/wake/cancel",
            200,
            r#"{"ok":true,"canceled":false}"#,
        )])
        .await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.cancel_wake(7).await.unwrap();
        assert!(resp.ok);
        assert!(!resp.canceled, "已终结的触发器是幂等 no-op");

        let recorded = server.recorded();
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].path, "/api/wake/cancel");
        let body: serde_json::Value = serde_json::from_str(&recorded[0].body).unwrap();
        assert_eq!(body, serde_json::json!({"id": 7}));
    }

    // ============================================================
    // 归档（POST / GET /api/session/archive）
    // ============================================================

    const ARCHIVE_OK_BODY: &str = r#"{"ok":true,"session_id":"sid-1","archived":true,
        "changed":true,"detail":"archived"}"#;

    #[tokio::test]
    async fn archive_session_posts_the_state_and_parses_the_result() {
        let server = MockGateway::start(vec![("/api/session/archive", 200, ARCHIVE_OK_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.archive_session("sid-1", true).await.unwrap();
        assert!(resp.ok && resp.archived && resp.changed);
        assert_eq!(resp.session_id, "sid-1");
        assert_eq!(resp.detail, "archived");

        let recorded = server.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].path, "/api/session/archive");
        let body: serde_json::Value = serde_json::from_str(&recorded[0].body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"session_id": "sid-1", "archived": true}),
            "恢复方向也必须发 archived=false（wire 上是一个状态，不是一个动作对）"
        );

        let _ = client.archive_session("sid-1", false).await;
    }

    #[tokio::test]
    async fn archive_session_error_keeps_the_structured_code() {
        let server = MockGateway::start(vec![(
            "/api/session/archive",
            404,
            r#"{"error":"session_archived","detail":"session 'x' is archived; restore it before use"}"#,
        )])
        .await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let err = client.archive_session("x", false).await.unwrap_err();
        assert!(err.is_session_archived(), "{err}");
        assert!(
            err.is_not_found(),
            "归档命中仍是 404（与真不存在同码，不同 error）"
        );
    }

    #[tokio::test]
    async fn list_archived_gets_and_parses_the_index_projection() {
        const BODY: &str = r#"{"sessions":[
            {"id":"old-1","name":"old chat","archived_at":"2026-10-01T10:00:00",
             "tags":["favorite"],"model_display_name":"DeepSeek Flash"},
            {"id":"old-2"}
        ]}"#;
        let server = MockGateway::start(vec![("/api/session/archive", 200, BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.list_archived().await.unwrap();
        assert_eq!(resp.sessions.len(), 2);
        assert_eq!(resp.sessions[0].id, "old-1");
        assert_eq!(resp.sessions[0].tags, vec!["favorite".to_string()]);
        assert_eq!(
            resp.sessions[0].model_display_name.as_deref(),
            Some("DeepSeek Flash")
        );
        // 缺省字段不炸（重建条目可能缺 archived_at）。
        assert_eq!(resp.sessions[1].archived_at, None);

        let recorded = server.recorded();
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(recorded[0].path, "/api/session/archive");
    }

    // ============================================================
    // 缓存账本（GET /api/session/cache）
    // ============================================================

    /// 契约的完整响应形状（L1 的真端点此刻还没实现，这是离线唯一可核对的样本）。
    const CACHE_REPORT_BODY: &str = r#"{
        "session_id": "sid-1",
        "summary": {"calls": 42, "prompt_tokens": 590000, "cached_tokens": 484000,
                    "expected_tokens": 520000, "theory_rate": 0.881,
                    "actual_rate": 0.82, "provider_debt_rate": 0.061},
        "forks": [{"ts": "2026-10-18T15:41:02.123", "index": 3, "label": "skills:pdf-tools",
                   "kind": "insert", "blame": "external", "avoidable": true,
                   "tokens_lost": 14200, "segments_affected": 12,
                   "verdict": "prefix_broken",
                   "detail": {"path": "/home/u/.wing/core/skills/pdf-tools", 
                              "mtime": "2026-10-18T15:40:58.010", "size": 1234,
                              "ref_ts": "2026-10-18T15:39:00.500",
                              "sha_before": "9f2c1a3b4d5e6f70",
                              "sha_after": "8e1b2c3d4e5f6071"}}],
        "calls": [{"ts": "2026-10-18T15:41:02.123", "model": "deepseek-v3",
                   "purpose": "main", "prompt": 14200, "cached": 0, "expected": null,
                   "verdict": "prefix_broken", "fp": "ab12cd34ef567890"}]
    }"#;

    #[tokio::test]
    async fn get_cache_report_hits_the_frozen_path_query_and_auth() {
        let server = MockGateway::start(vec![("/api/session/cache", 200, CACHE_REPORT_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), Some("secret-key")).unwrap();

        let resp = client.get_cache_report("sid-1", 20).await.unwrap();
        assert_eq!(resp.session_id, "sid-1");
        assert_eq!(resp.summary.calls, 42);
        assert_eq!(resp.summary.expected_tokens, 520_000);
        assert_eq!(resp.summary.theory_rate, Some(0.881));
        assert_eq!(resp.summary.actual_rate, Some(0.82));
        assert_eq!(resp.summary.provider_debt_rate, Some(0.061));
        assert_eq!(resp.forks.len(), 1);
        let fork = &resp.forks[0];
        assert_eq!(fork.index, 3);
        assert_eq!(fork.label, "skills:pdf-tools");
        assert_eq!(fork.kind, "insert");
        assert_eq!(fork.blame.as_deref(), Some("external"));
        assert_eq!(fork.avoidable, Some(true));
        assert_eq!(fork.tokens_lost, Some(14_200));
        assert_eq!(fork.segments_affected, 12);
        assert_eq!(
            fork.detail.path.as_deref(),
            Some("/home/u/.wing/core/skills/pdf-tools")
        );
        assert_eq!(
            fork.detail.mtime.as_deref(),
            Some("2026-10-18T15:40:58.010")
        );
        assert_eq!(fork.detail.size, Some(1234));
        assert_eq!(fork.detail.sha_before.as_deref(), Some("9f2c1a3b4d5e6f70"));
        assert_eq!(fork.detail.sha_after.as_deref(), Some("8e1b2c3d4e5f6071"));
        assert_eq!(resp.calls.len(), 1);
        assert_eq!(
            resp.calls[0].expected, None,
            "无参照的调用 expected 是 null"
        );

        let recorded = server.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(
            recorded[0].path, "/api/session/cache?session_id=sid-1&limit=20",
            "session_id 与 limit 都是 query 参数"
        );
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer secret-key")
        );
    }

    /// 空账本（会话不存在 / 还没调用）也走 200：全 0 summary + 空数组，不 404。
    #[tokio::test]
    async fn get_cache_report_tolerates_an_empty_ledger() {
        const EMPTY: &str = r#"{"session_id":"sid-1",
            "summary":{"calls":0,"prompt_tokens":0,"cached_tokens":0,"expected_tokens":0,
                       "theory_rate":null,"actual_rate":null,"provider_debt_rate":null},
            "forks":[],"calls":[]}"#;
        let server = MockGateway::start(vec![("/api/session/cache", 200, EMPTY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.get_cache_report("sid-1", 200).await.unwrap();
        assert_eq!(resp.summary.calls, 0);
        assert_eq!(resp.summary.theory_rate, None, "分母为 0 → null，不是 0.0");
        assert!(resp.forks.is_empty() && resp.calls.is_empty());
    }

    /// 缺少 response 的任一结构字段都是协议错误，不再按空账本兜底。
    #[tokio::test]
    async fn get_cache_report_rejects_a_missing_ledger_structure() {
        const EMPTY: &str = r#"{"session_id":"sid-1",
            "summary":{"calls":0,"prompt_tokens":0,"cached_tokens":0,"expected_tokens":0,
                       "theory_rate":null,"actual_rate":null,"provider_debt_rate":null},
            "forks":[],"calls":[]}"#;
        let mut invalid = vec!["{}".to_string()];
        for key in ["session_id", "summary", "forks", "calls"] {
            let mut body: serde_json::Value = serde_json::from_str(EMPTY).unwrap();
            body.as_object_mut().unwrap().remove(key);
            invalid.push(body.to_string());
        }
        for key in [
            "calls",
            "prompt_tokens",
            "cached_tokens",
            "expected_tokens",
            "theory_rate",
            "actual_rate",
            "provider_debt_rate",
        ] {
            let mut body: serde_json::Value = serde_json::from_str(EMPTY).unwrap();
            body["summary"].as_object_mut().unwrap().remove(key);
            invalid.push(body.to_string());
        }
        for (pointer, keys) in [
            (
                "/forks/0",
                vec![
                    "ts",
                    "index",
                    "label",
                    "kind",
                    "blame",
                    "avoidable",
                    "tokens_lost",
                    "segments_affected",
                    "verdict",
                    "detail",
                ],
            ),
            (
                "/forks/0/detail",
                vec!["path", "mtime", "size", "ref_ts", "sha_before", "sha_after"],
            ),
            (
                "/calls/0",
                vec![
                    "ts", "model", "purpose", "prompt", "cached", "expected", "verdict", "fp",
                ],
            ),
        ] {
            for key in keys {
                let mut body: serde_json::Value = serde_json::from_str(CACHE_REPORT_BODY).unwrap();
                body.pointer_mut(pointer)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove(key);
                invalid.push(body.to_string());
            }
        }
        for body in invalid {
            let server = MockGateway::start(vec![("/api/session/cache", 200, &body)]).await;
            let client = GatewayClient::new(server.url.clone(), None).unwrap();
            let error = match client.get_cache_report("sid-1", 20).await {
                Ok(value) => panic!("accepted invalid body {body}: {value:?}"),
                Err(error) => error,
            };
            assert!(
                matches!(error, crate::ApiClientError::Deserialize(_)),
                "{body}: {error}"
            );
        }
    }

    /// 后端把 `blame` 声明成 `str | None`（派生值，判定不适用时给 `null`）。
    #[tokio::test]
    async fn get_cache_report_tolerates_a_null_blame() {
        const NULL_BLAME: &str = r#"{"session_id":"sid-1",
            "summary":{"calls":1,"prompt_tokens":10,"cached_tokens":0,"expected_tokens":0,
                       "theory_rate":0.0,"actual_rate":0.0,"provider_debt_rate":null},
            "forks":[{"ts":"2026-10-18T15:41:02.123","index":3,"label":"rules:/etc/r.md",
                      "kind":"remove","blame":null,"avoidable":null,
                      "tokens_lost":null,"segments_affected":2,"verdict":"prefix_broken",
                      "detail":{"path":null,"mtime":null,"size":null,"ref_ts":null,
                                "sha_before":null,"sha_after":null}}],
            "calls":[]}"#;
        let server = MockGateway::start(vec![("/api/session/cache", 200, NULL_BLAME)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.get_cache_report("sid-1", 20).await.unwrap();
        assert_eq!(resp.forks.len(), 1);
        assert_eq!(resp.forks[0].blame, None);
        assert_eq!(resp.forks[0].avoidable, None);
        assert_eq!(resp.forks[0].tokens_lost, None, "显式 null → None");
        assert_eq!(resp.forks[0].detail.sha_before, None);
    }

    // ---- 用量聚合（GET /api/usage） ----

    const USAGE_BODY: &str = r#"{
        "range": {"since": "2026-08-03", "until": "2026-10-23", "data_since": "2026-10-20"},
        "group_by": "day",
        "totals": {"sessions": 59, "user_messages": 1539,
                   "llm_calls": 7516, "tool_calls": 8316, "tool_errors": 146,
                   "prompt_tokens": 1360000000, "completion_tokens": 4800000,
                   "cached_tokens": 1351840000, "llm_time_ms": 72000000,
                   "tool_time_ms": 2040000},
        "rows": [{"key": "2026-10-23", "label": null, "parent_session_id": null,
                  "sessions": 6, "user_messages": 34,
                  "llm_calls": 156, "tool_calls": 210, "tool_errors": 2,
                  "prompt_tokens": 1200000, "completion_tokens": 45600,
                  "cached_tokens": 936000, "llm_time_ms": 6000000,
                  "tool_time_ms": 340000}],
        "truncated": false
    }"#;

    #[tokio::test]
    async fn get_usage_sends_the_query_in_a_fixed_order() {
        let server = MockGateway::start(vec![("/api/usage", 200, USAGE_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), Some("secret-key")).unwrap();

        let resp = client
            .get_usage(&UsageQuery {
                since: Some("2026-08-03".into()),
                until: Some("2026-10-23".into()),
                group_by: Some("day".into()),
                session_id: None,
                tree: false,
                limit: Some(20),
            })
            .await
            .unwrap();

        // 扁平的 row：`key`/`label`/`parent_session_id` + 全部度量都在同一层。
        assert_eq!(resp.group_by, "day");
        assert_eq!(resp.range.since, "2026-08-03");
        assert_eq!(resp.range.until, "2026-10-23");
        assert_eq!(resp.range.data_since.as_deref(), Some("2026-10-20"));
        assert_eq!(resp.totals.prompt_tokens, 1_360_000_000);
        assert_eq!(resp.rows.len(), 1);
        assert_eq!(resp.rows[0].key, "2026-10-23");
        assert_eq!(resp.rows[0].label, None);
        assert_eq!(resp.rows[0].measures.llm_calls, 156);
        assert_eq!(resp.rows[0].measures.tokens(), 1_245_600);
        assert!(resp.rows[0].measures.has_flow());
        assert!(!resp.truncated);

        let recorded = server.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(
            recorded[0].path, "/api/usage?since=2026-08-03&until=2026-10-23&group_by=day&limit=20",
            "缺席的参数不发（网关用自己的缺省）"
        );
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer secret-key")
        );
    }

    /// `tree` 只在为真时发；`session_id` 与它一起构成会话作用域。
    #[tokio::test]
    async fn get_usage_sends_tree_only_when_it_is_on() {
        let server = MockGateway::start(vec![("/api/usage", 200, USAGE_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        client
            .get_usage(&UsageQuery {
                since: Some("all".into()),
                until: None,
                group_by: Some("session".into()),
                session_id: Some("sid-1".into()),
                tree: true,
                limit: None,
            })
            .await
            .unwrap();
        assert_eq!(
            server.recorded()[0].path,
            "/api/usage?since=all&group_by=session&session_id=sid-1&tree=true"
        );
    }

    /// 最小形状（`range` 只有两个键、`rows` 空）也必须解析得动：`data_since` 缺席 = None。
    #[tokio::test]
    async fn get_usage_tolerates_a_response_without_data_since() {
        const BARE: &str = r#"{"range":{"since":"2026-08-03","until":"2026-10-23"},
            "group_by":"day","totals":{},"rows":[]}"#;
        let server = MockGateway::start(vec![("/api/usage", 200, BARE)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let resp = client.get_usage(&UsageQuery::default()).await.unwrap();
        assert_eq!(resp.range.data_since, None);
        assert_eq!(resp.totals, UsageMeasures::default(), "各度量缺省全 0");
        assert!(resp.rows.is_empty());
        assert!(!resp.truncated);
        assert_eq!(server.recorded()[0].path, "/api/usage", "空查询不发 ?");
    }

    /// 404（未知会话）走结构化错误面，调用方据 `--session` 与否决定文案。
    #[tokio::test]
    async fn get_usage_surfaces_a_404_for_an_unknown_session() {
        let server = MockGateway::start(vec![(
            "/api/usage",
            404,
            r#"{"error":"not_found","detail":"session not found: 'ghost'"}"#,
        )])
        .await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let err = client
            .get_usage(&UsageQuery {
                session_id: Some("ghost".into()),
                ..UsageQuery::default()
            })
            .await
            .unwrap_err();
        assert!(err.is_not_found(), "{err}");
        assert!(err.to_string().contains("session not found"), "{err}");
    }

    #[tokio::test]
    async fn upload_media_without_a_name_omits_the_query_key() {
        let server = MockGateway::start(vec![("/api/session/media", 200, MEDIA_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), None).unwrap();

        let media = client
            .upload_media("sid-2", vec![1, 2, 3], None)
            .await
            .unwrap();
        // 不带 name 上传是常态：query 里没有该键；响应里有什么就用什么。
        assert_eq!(media.name.as_deref(), Some("shot.jpg"));
        assert_eq!(
            server.recorded()[0].path,
            "/api/session/media?session_id=sid-2"
        );
    }

    #[tokio::test]
    async fn upload_media_rejections_carry_the_wire_error() {
        // 400（非图 / 超限）/ 404（会话不存在）都走既有的结构化错误面。
        let bad = MockGateway::start(vec![(
            "/api/session/media",
            400,
            r#"{"error":"bad_media","detail":"not an image"}"#,
        )])
        .await;
        let client = GatewayClient::new(bad.url.clone(), None).unwrap();
        let err = client
            .upload_media("sid", vec![1, 2, 3], None)
            .await
            .unwrap_err();
        match &err {
            ApiClientError::Api { status, detail, .. } => {
                assert_eq!(*status, 400);
                assert!(detail.contains("not an image"), "{detail}");
            }
            other => panic!("expected Api error, got {other:?}"),
        }

        let missing = MockGateway::start(vec![(
            "/api/session/media",
            404,
            r#"{"error":"not_found","detail":"unknown session"}"#,
        )])
        .await;
        let client = GatewayClient::new(missing.url.clone(), None).unwrap();
        let err = client
            .upload_media("gone", vec![1], None)
            .await
            .unwrap_err();
        assert!(err.is_not_found(), "{err}");
    }

    /// 字节直出不是 JSON：响应体必须原样回来（不能被当作结构体解析）。
    #[tokio::test]
    async fn read_media_returns_the_raw_body_and_asks_the_right_question() {
        let server = MockGateway::start(vec![("/api/session/media", 200, RAW_MEDIA_BODY)]).await;
        let client = GatewayClient::new(server.url.clone(), Some("k3y")).unwrap();

        let bytes = client.read_media("sid-9", &"ab".repeat(32)).await.unwrap();
        assert_eq!(bytes, RAW_MEDIA_BODY.as_bytes());

        let recorded = server.recorded();
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(
            recorded[0].path,
            format!(
                "/api/session/media?session_id=sid-9&media_id={}",
                "ab".repeat(32)
            )
        );
        assert_eq!(
            recorded[0].authorization.as_deref(),
            Some("Bearer k3y"),
            "字节通道走请求头鉴权（?api_key= 是给 <img> 的）"
        );
        assert!(recorded[0].body_raw.is_empty(), "读端点没有请求体");
    }

    /// 超限在**读之前**就拒（`Content-Length` 预检）：远端可以无限流，缓冲不能跟着它长。
    #[tokio::test]
    async fn read_media_refuses_an_oversize_body_before_buffering_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            // 声明的长度超上限，一个字节的 body 都不发。
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n",
                MAX_MEDIA_BODY_BYTES + 1
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.flush().await;
            // 不关连接：真去收 body 的调用会卡住并超时（反面证据）。
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let client = GatewayClient::new(url, None).unwrap();
        let err = client.read_media("sid", &"a".repeat(64)).await.unwrap_err();
        assert!(
            matches!(err, ApiClientError::TooLarge { limit } if limit == MAX_MEDIA_BODY_BYTES),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn read_media_rejections_carry_the_wire_error() {
        for (status, body) in [
            (
                404u16,
                r#"{"error":"not_found","detail":"media not found"}"#,
            ),
            (
                404,
                r#"{"error":"session_archived","detail":"session is archived"}"#,
            ),
        ] {
            let server = MockGateway::start(vec![("/api/session/media", status, body)]).await;
            let client = GatewayClient::new(server.url.clone(), None).unwrap();
            let err = client.read_media("sid", &"a".repeat(64)).await.unwrap_err();
            match &err {
                ApiClientError::Api {
                    status: got,
                    detail,
                    body,
                    ..
                } => {
                    assert_eq!(*got, 404);
                    assert!(!detail.is_empty(), "{detail}");
                    assert!(body.is_some(), "结构化错误体不该被吞掉");
                }
                other => panic!("expected Api error, got {other:?}"),
            }
        }
    }
}
