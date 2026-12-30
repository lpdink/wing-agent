//! API client error types.

use crate::models::ErrorResponse;

/// Gateway HTTP client 的所有错误类型。
#[derive(Debug, thiserror::Error)]
pub enum ApiClientError {
    /// HTTP 请求失败（网络错误、超时等）。
    #[error("HTTP request failed: {0}")]
    Transport(#[from] reqwest::Error),

    /// 服务端返回了错误响应（4xx / 5xx）。
    #[error("API error ({status}): {detail}")]
    Api {
        status: u16,
        detail: String,
        /// 如果服务端返回了结构化的 ErrorResponse，保存在这里。
        body: Option<ErrorResponse>,
    },

    /// A successful HTTP status that does not confirm completion of the operation.
    #[error("unexpected response status {status} (expected {expected})")]
    UnexpectedStatus { status: u16, expected: u16 },

    /// 响应体反序列化失败。
    #[error("failed to deserialize response: {0}")]
    Deserialize(#[from] serde_json::Error),

    /// 响应体超过了客户端上限（字节直出端点：远端可以无限流，缓冲要有界）。
    #[error("response body exceeds the client limit of {limit} bytes")]
    TooLarge { limit: usize },

    /// API key 含非法 HTTP header 字符。
    #[error("invalid API key for HTTP header: {0}")]
    InvalidApiKey(#[from] reqwest::header::InvalidHeaderValue),

    /// WS 连接或握手错误（tool host 使用）。
    #[error("connection error: {0}")]
    Connection(String),
}

impl ApiClientError {
    /// 服务端明确回答"资源不存在"（404）。
    ///
    /// 404 由调用方按该端点的资源语义处理。
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api { status: 404, .. })
    }

    /// 结构化错误码判定：状态码 + `ErrorResponse.error` 双判据，不嗅探 detail
    /// 文案（文案会变，`error` 码才是协议）。body 不可解析时不判定。
    fn api_error_is(&self, status: u16, code: &str) -> bool {
        matches!(
            self,
            Self::Api {
                status: actual,
                body: Some(body),
                ..
            } if *actual == status && body.error == code
        )
    }

    /// A newer connection owns the namespace. This WS connection cannot reclaim it.
    pub fn is_tool_host_superseded(&self) -> bool {
        self.api_error_is(409, "tool_host_superseded")
    }

    /// The memory writer could not acquire the lock before making changes.
    pub fn is_memory_busy(&self) -> bool {
        self.api_error_is(503, "memory_busy")
    }

    /// The memory database needs schema recovery before it can be used.
    pub fn is_memory_schema_error(&self) -> bool {
        self.api_error_is(503, "memory_schema_error")
    }

    /// The gateway could not confirm whether the write committed.
    pub fn is_memory_write_unconfirmed(&self) -> bool {
        self.api_error_is(503, "memory_write_unconfirmed")
    }

    /// The requested mutation targeted a read-only history projection.
    pub fn is_memory_trace_read_only(&self) -> bool {
        self.api_error_is(409, "memory_trace_read_only")
    }

    /// The gateway reports that the operation timed out.
    pub fn is_gateway_timeout(&self) -> bool {
        self.api_error_is(504, "gateway_timeout")
    }

    /// Whether a failed memory write may have committed before the error became visible.
    pub fn memory_write_may_have_committed(&self) -> bool {
        match self {
            Self::Transport(error) => {
                !error.is_builder() && (error.is_timeout() || !error.is_connect())
            }
            Self::Api {
                status: 300..=399 | 408 | 500..=599,
                ..
            } => !self.is_setup_mode() && !self.is_memory_busy() && !self.is_memory_schema_error(),
            Self::UnexpectedStatus { .. } | Self::Deserialize(_) => true,
            _ => false,
        }
    }

    /// 网关处于 **setup mode**（配置缺失 / 非法时的降级启动，只服务 settings 端点）。
    pub fn is_setup_mode(&self) -> bool {
        self.api_error_is(503, "setup_mode")
    }

    /// The session was found, but the requested branch target was not a message.
    pub fn is_branch_target_not_found(&self) -> bool {
        self.api_error_is(404, "branch_target_not_found")
    }

    /// 会话已被归档（404 + 结构化 `error="session_archived"`）。
    ///
    /// 与"真不存在"（404 `not_found`）区分：归档是一条**可行动**的结论
    /// （恢复它再继续），调用方应给出恢复指引而不是干巴巴的"找不到"。
    pub fn is_session_archived(&self) -> bool {
        self.api_error_is(404, "session_archived")
    }

    /// 保存设置时的**乐观并发冲突**（409：持有指纹与磁盘不一致）。
    ///
    /// 这不是请求非法，而是"别人先改了"——调用方应重新 `settings_get()` 后重试，
    /// 不做三方合并。
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Api { status: 409, .. })
    }

    /// 隐式唤醒登记被防环拒绝（409 + 结构化 `error="wake_cycle"`）。
    ///
    /// `wing run` 缺省 notify 的新边会在 active 唤醒图上闭环（子会话给父传消息时
    /// 反向订阅父的 done）。这不是投递失败：prompt 照发，只是不登记那条唤醒。
    pub fn is_wake_cycle(&self) -> bool {
        self.api_error_is(409, "wake_cycle")
    }
}

/// 从 reqwest::Response 中提取 ApiClientError::Api。
pub(crate) async fn extract_api_error(resp: reqwest::Response) -> ApiClientError {
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();

    // 尝试反序列化为结构化的 ErrorResponse
    let body: Option<ErrorResponse> = serde_json::from_str(&text).ok();

    let detail = body
        .as_ref()
        .and_then(|e| e.detail.as_deref())
        .unwrap_or(&text)
        .to_string();

    ApiClientError::Api {
        status,
        detail,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_err(status: u16) -> ApiClientError {
        ApiClientError::Api {
            status,
            detail: "detail".to_string(),
            body: None,
        }
    }

    #[test]
    fn is_not_found_matches_404_only() {
        assert!(api_err(404).is_not_found());
        assert!(!api_err(400).is_not_found());
        assert!(!api_err(500).is_not_found());
        // 非服务端应答的错误（网络层/连接层）同样不是 404。
        assert!(!ApiClientError::Connection("reset".into()).is_not_found());
    }

    fn api_err_with_body(status: u16, error: &str) -> ApiClientError {
        ApiClientError::Api {
            status,
            detail: "detail".to_string(),
            body: Some(ErrorResponse {
                error: error.to_string(),
                detail: None,
                session_id: None,
                uuid: None,
            }),
        }
    }

    #[test]
    fn tool_host_superseded_requires_status_and_code() {
        let code = "tool_host_superseded";
        assert!(api_err_with_body(409, code).is_tool_host_superseded());
        assert!(!api_err_with_body(503, code).is_tool_host_superseded());
        assert!(!api_err_with_body(409, "conflict").is_tool_host_superseded());
        assert!(!api_err(409).is_tool_host_superseded());
    }

    #[test]
    fn branch_target_misses_require_the_status_and_structured_code() {
        let code = "branch_target_not_found";
        let target = api_err_with_body(404, code);
        assert!(target.is_not_found() && target.is_branch_target_not_found());
        assert!(!api_err_with_body(400, code).is_branch_target_not_found());
        assert!(!api_err(404).is_branch_target_not_found());
        for other in ["not_found", "session_archived"] {
            assert!(!api_err_with_body(404, other).is_branch_target_not_found());
        }
    }

    #[test]
    fn is_session_archived_requires_404_and_the_error_code() {
        assert!(api_err_with_body(404, "session_archived").is_session_archived());
        // 结构化码是唯一判据：同码不同 error 不命中。
        assert!(!api_err_with_body(404, "not_found").is_session_archived());
        // 同 error 不同码不命中（防御：错误码可被任何层改写）。
        assert!(!api_err_with_body(409, "session_archived").is_session_archived());
        // 无结构化 body / 连接层错误不命中。
        assert!(!api_err(404).is_session_archived());
        assert!(!ApiClientError::Connection("reset".into()).is_session_archived());
    }

    #[test]
    fn is_setup_mode_requires_503_and_the_error_code() {
        // 真信号：503 + error=setup_mode。
        assert!(api_err_with_body(503, "setup_mode").is_setup_mode());
        // 没有结构化 body 就无从判定（不猜 detail 文案）。
        assert!(!api_err(503).is_setup_mode());
        // 别的状态码 / 别的 error 码都不算。
        assert!(!api_err_with_body(500, "setup_mode").is_setup_mode());
        assert!(!api_err_with_body(503, "validation_error").is_setup_mode());
        // 非服务端应答的错误同样不是。
        assert!(!ApiClientError::Connection("closed".into()).is_setup_mode());
    }

    #[test]
    fn is_conflict_matches_409_only() {
        assert!(api_err(409).is_conflict());
        assert!(api_err_with_body(409, "fingerprint_mismatch").is_conflict());
        assert!(!api_err(400).is_conflict());
        assert!(!api_err_with_body(503, "setup_mode").is_conflict());
        assert!(!ApiClientError::Connection("reset".into()).is_conflict());
    }

    #[test]
    fn is_wake_cycle_requires_409_and_the_error_code() {
        assert!(api_err_with_body(409, "wake_cycle").is_wake_cycle());
        // 结构化码是唯一判据：裸 409（无 body）/ 别的码 / 别的状态码都不命中。
        assert!(!api_err(409).is_wake_cycle());
        assert!(!api_err_with_body(409, "conflict").is_wake_cycle());
        assert!(!api_err_with_body(400, "wake_cycle").is_wake_cycle());
        assert!(!ApiClientError::Connection("reset".into()).is_wake_cycle());
    }
}
