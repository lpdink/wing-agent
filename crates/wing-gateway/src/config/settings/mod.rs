//! Config document edits and post-commit settlement under the configuration owner.

mod document;
mod emit;
mod save;

use std::sync::Arc;

use serde_json::json;

use super::{BootMode, ConfigService, Problem, ReloadReport, blocking, reload, state_error};
use crate::boundary::{
    ErrorKind, Result,
    event::{Audience, Event, EventSink},
};

pub use super::routes::settings_routes;
pub(super) use save::{SetRequest, SetResponse};

pub(super) struct SavedSettings {
    pub fingerprint: String,
    pub changed: Vec<String>,
    pub restart_required: Vec<String>,
}

/// Most recent post-commit failure, retained even if the saving client disconnected.
#[derive(Clone)]
pub struct SettingsFailure {
    pub fingerprint: String,
    pub activation: Vec<Problem>,
    pub notification: Option<ErrorKind>,
}

impl ConfigService {
    pub fn last_failure(&self) -> Result<Option<SettingsFailure>> {
        Ok(self
            .state
            .read()
            .map_err(|_| state_error())?
            .settings_failure
            .clone())
    }

    pub(super) fn settings_diagnostics(&self) -> Result<(BootMode, Option<SettingsFailure>)> {
        let state = self.state.read().map_err(|_| state_error())?;
        Ok((state.mode.clone(), state.settings_failure.clone()))
    }

    pub(super) async fn set(self: &Arc<Self>, request: SetRequest) -> Result<SetResponse> {
        self.serial(|service| service.apply_settings(request)).await
    }

    async fn apply_settings(self: Arc<Self>, request: SetRequest) -> Result<SetResponse> {
        let path = self.config_path.clone();
        reload::check_stop(&self.control.stop)?;
        let outcome = blocking(move || save::save(&path, request)).await?;
        let (effective, change, backup_path, mut warnings) = match outcome {
            save::Outcome::Rejected(receipt) => return Ok(receipt),
            save::Outcome::Saved {
                effective,
                change,
                backup_path,
                warnings,
            } => (effective, change, backup_path, warnings),
        };
        let activation = self
            .activate_document(effective)
            .await
            .unwrap_or_else(|error| reload::ActivationReport {
                reload: ReloadReport::failed("runtime", error.detail),
                setup_mode_exited: false,
            });
        let mut report = activation.reload;
        warnings.append(&mut report.warnings);
        let notification = match self.event_sink() {
            Ok(Some(events)) => reload::invoke(async { publish(events, &change) })
                .await
                .err()
                .map(|error| error.kind),
            Ok(None) => None,
            Err(error) => Some(error.kind),
        };
        if let Some(kind) = notification {
            warnings.push(format!("settings_changed event failed ({kind:?})"));
        }
        self.record_settings_failure(&change.fingerprint, &report, notification, &mut warnings);
        Ok(SetResponse {
            ok: true,
            fingerprint: change.fingerprint,
            problems: Vec::new(),
            changed: change.changed,
            restart_required: change.restart_required,
            reload: Some(report),
            setup_mode_exited: activation.setup_mode_exited,
            backup_path,
            warnings,
        })
    }

    fn record_settings_failure(
        &self,
        fingerprint: &str,
        report: &ReloadReport,
        notification: Option<ErrorKind>,
        warnings: &mut Vec<String>,
    ) {
        let activation = activation_problems(report);
        let failed = !activation.is_empty() || notification.is_some();
        if failed {
            let steps = report
                .results
                .iter()
                .filter_map(|item| (!item.ok).then_some(item.name))
                .collect::<Vec<_>>();
            tracing::error!(%fingerprint, ?steps, ?notification, "settings saved with post-commit failures");
        }
        match self.state.write() {
            Ok(mut state) => {
                state.settings_failure = failed.then(|| SettingsFailure {
                    fingerprint: fingerprint.to_owned(),
                    activation,
                    notification,
                });
            }
            Err(_) => warnings.push("could not retain settings activation diagnostics".into()),
        }
    }

    pub(super) fn clear_activation_failure(&self, fingerprint: &str) -> Result<()> {
        let mut state = self.state.write().map_err(|_| state_error())?;
        if let Some(failure) = state
            .settings_failure
            .as_mut()
            .filter(|failure| failure.fingerprint == fingerprint)
        {
            failure.activation.clear();
            if failure.notification.is_none() {
                state.settings_failure = None;
            }
        }
        Ok(())
    }
}

fn publish(events: &dyn EventSink, change: &SavedSettings) -> Result<()> {
    events.publish(
        Audience::Global,
        Event {
            kind: "settings_changed".into(),
            session_id: None,
            request_id: uuid::Uuid::new_v4().simple().to_string(),
            created_at: chrono::Local::now().naive_local(),
            uuid: None,
            // BASE sets setup_mode_exited on the HTTP receipt and leaves the event at its default.
            fields: [
                ("changed".into(), json!(change.changed)),
                ("restart_required".into(), json!(change.restart_required)),
                ("fingerprint".into(), json!(change.fingerprint)),
                ("setup_mode_exited".into(), json!(false)),
            ]
            .into_iter()
            .collect(),
        },
    )
}

fn activation_problems(report: &ReloadReport) -> Vec<Problem> {
    if report.ok {
        return Vec::new();
    }
    let mut problems = report
        .results
        .iter()
        .filter(|item| !item.ok)
        .map(|item| {
            let mut problem = Problem::document(format!(
                "{}: {}",
                item.name,
                item.detail.as_deref().unwrap_or("activation failed")
            ));
            problem.hint = Some("配置已保存，请检查失败的生效步骤后重试");
            problem
        })
        .collect::<Vec<_>>();
    if problems.is_empty() {
        let detail = report
            .results
            .first()
            .and_then(|step| step.detail.as_deref())
            .unwrap_or("configuration activation failed");
        problems.push(Problem::document(format!("runtime: {detail}")));
    }
    problems
}

#[cfg(test)]
mod tests;
