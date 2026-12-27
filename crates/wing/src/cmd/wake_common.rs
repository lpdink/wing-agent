//! `wing watch` 与 `wing wake` 共用的三形态分发（创建 / 列表 / 取消）。
//!
//! 两个子命令是同一组端点（`POST /api/wake/create` · `GET /api/wake/list` ·
//! `POST /api/wake/cancel`）上的两种登记方式，输出形状也只有一处差别：Create 的
//! 请求体（会话型 vs 定时型）。形态判定与各自的拒绝文案留在两个子命令里——那是
//! 用户可见措辞，两边本就不同。

use anyhow::{Result, anyhow};
use wing_api_client::ApiClientError;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::{WakeCreateRequest, WakeInfo};

use super::common;
use super::wake::{WakeCancelOutput, WakeOutput, format_wake_detail, format_wakes};
use crate::config::AppConfig;
use crate::config::ThemePalette;

/// 本次调用是哪一种形态（三种形态的参数集合互斥）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WakeMode {
    Create,
    List,
    Cancel(i64),
}

pub(crate) enum WakeCall {
    Create(WakeCreateRequest),
    List { all: bool },
    Cancel(i64),
}

/// 按形态发请求并输出。
pub(crate) async fn dispatch(http: &GatewayApiClient, call: WakeCall, json: bool) -> Result<()> {
    match call {
        WakeCall::Cancel(id) => {
            let resp = http.cancel_wake(id).await?;
            if json {
                common::print_json_compact(&WakeCancelOutput {
                    id,
                    canceled: resp.canceled,
                });
            } else if resp.canceled {
                println!("canceled {id}");
            } else {
                println!("{id} was already finished (nothing to cancel)");
            }
        }
        WakeCall::List { all } => {
            let resp = http.list_wakes(all).await?;
            if json {
                common::print_json_compact(&resp.wakes);
            } else {
                print!("{}", render_wakes(&resp.wakes, all));
            }
        }
        WakeCall::Create(request) => {
            let resp = http
                .create_wake(&request)
                .await
                .map_err(|error| create_error(&request, error))?;
            if json {
                common::print_json_compact(&WakeOutput { wake: resp.wake });
            } else {
                print!("{}", format_wake_detail(&resp.wake));
            }
        }
    }
    Ok(())
}

fn create_error(request: &WakeCreateRequest, error: ApiClientError) -> anyhow::Error {
    // A lost receipt may follow a write. Response details can echo the
    // prompt, so unknown outcomes use only the status or error category.
    let reason = match &error {
        // Treat timeouts as inconclusive even if the transport also marks them as connect errors.
        ApiClientError::Transport(error) if error.is_timeout() => "request timed out".into(),
        ApiClientError::Transport(transport)
            if transport.is_builder() || transport.is_connect() =>
        {
            return error.into();
        }
        ApiClientError::Transport(error) if error.is_decode() => "invalid response body".into(),
        ApiClientError::Transport(error) if error.is_body() => {
            "could not read response body".into()
        }
        ApiClientError::Transport(_) => "HTTP request or response was interrupted".into(),
        ApiClientError::Api { .. } if error.is_setup_mode() => return error.into(),
        ApiClientError::Api {
            status: 400 | 401 | 403 | 404 | 405 | 409 | 422,
            ..
        }
        | ApiClientError::InvalidApiKey(_) => return error.into(),
        ApiClientError::Api { status, .. } => format!("API error ({status})"),
        ApiClientError::Deserialize(_) => "invalid response body".into(),
        ApiClientError::UnexpectedStatus { .. } | ApiClientError::TooLarge { .. } => {
            error.to_string()
        }
        ApiClientError::Connection(_) => "connection interrupted".into(),
    };

    let target = &request.target_session_id;
    let (context, risk, list_command) = if let Some(source) = &request.source_session_id {
        let events = request.on_events.as_deref().unwrap_or("done,ask");
        (
            format!("watch from {source:?} to {target:?} on {events:?}"),
            "the watch may have been created or refreshed. Retrying may reset the delivery limit or prompt if you pass those options again",
            "wing watch --list --all --json",
        )
    } else {
        let spec = request.spec.as_deref().unwrap_or_default();
        (
            format!("timer for {target:?} with requested schedule {spec:?}"),
            "the timer may have been created, and retrying may register a duplicate",
            "wing wake --list --all --json",
        )
    };
    anyhow!(
        "registration outcome unknown for {context} ({reason}): {risk}. \
         Before retrying, inspect `{list_command}`. An empty result does not guarantee a safe retry."
    )
}

/// 列表的人读形态：注入当前的调色板与输出环境（表格宽度按终端）。
fn render_wakes(wakes: &[WakeInfo], all: bool) -> String {
    let palette = ThemePalette::from_config(&AppConfig::load().colors);
    let out = common::TableOutput::detect();
    format_wakes(wakes, all, &palette, &out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::wake::timer_request;

    #[tokio::test]
    async fn build_and_connect_errors_keep_the_original_diagnostic() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let local = format!("http://{}", socket.local_addr().unwrap());
        let request = timer_request("every:30m", "synthetic", None, "test-target");
        for url in ["not a URL", &local] {
            let client = GatewayApiClient::new(url, None).unwrap();
            let error = client.create_wake(&request).await.unwrap_err();
            assert!(matches!(&error, ApiClientError::Transport(e)
                if !e.is_timeout() && (e.is_builder() || e.is_connect())));
            let original = error.to_string();
            assert_eq!(create_error(&request, error).to_string(), original);
        }
    }

    #[test]
    fn unconfirmed_errors_keep_safe_categories_without_response_values() {
        let marker = "SYNTHETIC_REFLECTED";
        let request = timer_request("every:30m", marker, None, "test-target");
        let decode = serde_json::from_str::<()>(&format!("\"{marker}\"")).unwrap_err();
        let cases = [
            (ApiClientError::Deserialize(decode), "invalid response body"),
            (
                ApiClientError::Connection(marker.into()),
                "connection interrupted",
            ),
            (
                ApiClientError::UnexpectedStatus {
                    status: 202,
                    expected: 200,
                },
                "unexpected response status 202",
            ),
        ];
        for (error, reason) in cases {
            let diagnostic = create_error(&request, error).to_string();
            assert!(diagnostic.contains(reason), "{diagnostic}");
            assert!(
                diagnostic.contains("registration outcome unknown"),
                "{diagnostic}"
            );
            assert!(!diagnostic.contains(marker), "{diagnostic}");
        }
    }
}
