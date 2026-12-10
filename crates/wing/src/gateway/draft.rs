//! HTTP operations for resolving a draft and submitting its first message.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use wing_api_client::ApiClientError;
use wing_api_client::models::{
    AgentOverride, CreateSessionRequest, CreateSessionResponse, ErrorResponse, SendMessageResponse,
    SubscribeRequest,
};

use crate::protocol::ClientRequest;

#[derive(Clone, Default, Serialize)]
pub(crate) struct ResolveAgentRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct ResolvedAgent {
    pub template_name: String,
    pub model: String,
    pub model_id: Option<String>,
    pub provider_name: Option<String>,
    pub model_display_name: Option<String>,
    #[serde(rename = "api_url")]
    _api_url: String,
    pub thinking: bool,
    pub reasoning_effort: Option<String>,
    pub yolo: bool,
    pub tools: Vec<String>,
    pub context_window_tokens: i64,
    pub keep_recent_tokens: i64,
    pub system_prompt: String,
    pub skills_info: String,
}

#[derive(Clone)]
pub(crate) struct DraftHttp {
    client: Client<HttpConnector, Full<Bytes>>,
    base_url: String,
    authorization: Option<HeaderValue>,
}

type DraftHttpResult<T> = Result<T, Box<ApiClientError>>;

impl DraftHttp {
    pub fn new(base_url: &str, api_key: Option<&str>) -> DraftHttpResult<Self> {
        let authorization = api_key
            .filter(|key| !key.is_empty())
            .map(|key| {
                HeaderValue::from_str(&format!("Bearer {key}")).map(|mut value| {
                    value.set_sensitive(true);
                    value
                })
            })
            .transpose()
            .map_err(ApiClientError::from)?;
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build_http(),
            base_url: base_url.to_owned(),
            authorization,
        })
    }

    pub async fn resolve(&self, request: &ResolveAgentRequest) -> DraftHttpResult<ResolvedAgent> {
        self.post("/api/agent/resolve", request, None).await
    }

    pub async fn create(
        &self,
        request: &CreateSessionRequest,
        thinking: Option<bool>,
    ) -> DraftHttpResult<CreateSessionResponse> {
        #[derive(Serialize)]
        struct CreateDraftSession<'a> {
            #[serde(flatten)]
            session: &'a CreateSessionRequest,
            #[serde(skip_serializing_if = "Option::is_none")]
            thinking: Option<bool>,
        }
        self.post(
            "/api/session/create",
            &CreateDraftSession {
                session: request,
                thinking,
            },
            None,
        )
        .await
    }

    pub async fn subscribe(&self, session_id: &str, client_id: &str) -> DraftHttpResult<()> {
        let request = SubscribeRequest {
            session_id: session_id.to_owned(),
            replay: Some(true),
        };
        let body = serde_json::to_vec(&request).map_err(ApiClientError::from)?;
        self.request(
            Method::POST,
            "/api/session/subscribe",
            body.into(),
            Some(client_id),
        )
        .await?;
        Ok(())
    }

    pub async fn send(&self, request: &ClientRequest) -> DraftHttpResult<SendMessageResponse> {
        self.post("/api/session/send", request, None).await
    }

    pub async fn validate_workspace(&self, path: &str) -> anyhow::Result<String> {
        #[derive(Deserialize)]
        struct Root {
            path: String,
            kind: String,
        }
        #[derive(Deserialize)]
        struct Roots {
            roots: Vec<Root>,
        }
        #[derive(Deserialize)]
        struct Directory {
            path: String,
        }

        let absolute = if path.starts_with('/') {
            path.to_owned()
        } else {
            let (kind, tail) = match path.split_once('/') {
                Some(("~", tail)) => ("home", tail),
                _ if path == "~" => ("home", ""),
                _ if path.starts_with('~') => {
                    anyhow::bail!("Use an absolute path for another user's home directory")
                }
                _ => ("cwd", path),
            };
            let roots: Roots = self.get("/api/workspace/roots").await?;
            let root = roots
                .roots
                .iter()
                .find(|root| root.kind == kind)
                // The gateway deduplicates its home and working directory.
                .or_else(|| {
                    (kind == "cwd")
                        .then(|| roots.roots.iter().find(|root| root.kind == "home"))
                        .flatten()
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("Gateway {kind} is unavailable; use an absolute path")
                })?;
            format!("{}/{tail}", root.path.trim_end_matches('/'))
        };
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", &absolute)
            .append_pair("limit", "1")
            .finish();
        let directory: Directory = self.get(&format!("/api/workspace/list?{query}")).await?;
        Ok(directory.path)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> DraftHttpResult<T> {
        let body = self.request(Method::GET, path, Bytes::new(), None).await?;
        Ok(serde_json::from_slice(&body).map_err(ApiClientError::from)?)
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
        client_id: Option<&str>,
    ) -> DraftHttpResult<T> {
        let body = serde_json::to_vec(body).map_err(ApiClientError::from)?;
        let body = self
            .request(Method::POST, path, body.into(), client_id)
            .await?;
        Ok(serde_json::from_slice(&body).map_err(ApiClientError::from)?)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
        client_id: Option<&str>,
    ) -> DraftHttpResult<Bytes> {
        let mut request = Request::builder().uri(format!("{}{path}", self.base_url));
        if method == Method::POST {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        let mut request = request.method(method);
        if let Some(value) = &self.authorization {
            request = request.header(AUTHORIZATION, value.clone());
        }
        if let Some(client_id) = client_id {
            request = request.header("X-Client-Id", client_id);
        }
        let request = request
            .body(Full::new(body))
            .map_err(|error| ApiClientError::Connection(error.to_string()))?;
        tokio::time::timeout(Duration::from_secs(8), async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| ApiClientError::Connection(error.to_string()))?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|error| ApiClientError::Connection(error.to_string()))?
                .to_bytes();
            if !status.is_success() {
                let error: Option<ErrorResponse> = serde_json::from_slice(&body).ok();
                let detail = error
                    .as_ref()
                    .and_then(|error| error.detail.clone())
                    .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
                return Err(Box::new(ApiClientError::Api {
                    status: status.as_u16(),
                    detail,
                    body: error,
                }));
            }
            Ok(body)
        })
        .await
        .map_err(|_| ApiClientError::Connection(format!("{path} timed out")))?
    }
}
