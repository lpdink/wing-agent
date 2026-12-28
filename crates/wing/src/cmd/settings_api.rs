//! Setting API 门面：四个 `/api/settings/*` 操作的可注入窄接口。
//!
//! `wing config`、首次运行向导和 TUI 设置面板在同一入口检查整份配置是否可以安全回写。
//!
//! trait 保持 `pub(crate)`：`async fn in trait` 的 lint 只针对公开 trait，静态分发即可（不用 `dyn`）。

use wing_api_client::models::{
    SettingNode, SettingsGetResponse, SettingsSchemaResponse, SettingsSetRequest,
    SettingsSetResponse, SettingsStatusResponse,
};
use wing_api_client::{ApiClientError, GatewayClient as GatewayApiClient};

pub(crate) fn load_error(error: &ApiClientError) -> String {
    match error {
        ApiClientError::Deserialize(e) => e.to_string(),
        _ => format!("载入设置失败：{error}"),
    }
}

pub(crate) trait SettingsApi {
    async fn load_settings(
        &self,
    ) -> Result<(SettingsSchemaResponse, SettingsGetResponse), ApiClientError> {
        let schema = self.schema().await?;
        let state = self.get(&schema.root).await?;
        Ok((schema, state))
    }

    /// `GET /api/settings/schema`
    async fn schema(&self) -> Result<SettingsSchemaResponse, ApiClientError>;
    /// `GET /api/settings/get`
    async fn get(&self, catalog: &SettingNode) -> Result<SettingsGetResponse, ApiClientError>;
    /// `GET /api/settings/status`
    async fn status(&self) -> Result<SettingsStatusResponse, ApiClientError>;
    /// `POST /api/settings/set`
    async fn set(&self, req: &SettingsSetRequest) -> Result<SettingsSetResponse, ApiClientError>;
}

impl SettingsApi for GatewayApiClient {
    async fn schema(&self) -> Result<SettingsSchemaResponse, ApiClientError> {
        self.settings_schema().await
    }

    async fn get(&self, catalog: &SettingNode) -> Result<SettingsGetResponse, ApiClientError> {
        self.settings_get_with(|raw| crate::shared::doc_edit::decode_settings(raw, catalog))
            .await
    }

    async fn status(&self) -> Result<SettingsStatusResponse, ApiClientError> {
        self.settings_status().await
    }

    async fn set(&self, req: &SettingsSetRequest) -> Result<SettingsSetResponse, ApiClientError> {
        self.settings_set(req).await
    }
}
