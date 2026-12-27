//! Validate a set of related assignments against one settings snapshot and submit it once.

use std::collections::HashMap;

use serde_json::Value;
use wing_api_client::ApiClientError;
use wing_api_client::models::{ApplyScope, PathStep, SettingKind, SettingNode, SettingsSetRequest};

use super::catalog::fetch_catalog_once;
use super::path::{coerce_value, normalize_steps, require_node, write_steps};
use super::write::format_write_response;
use super::{BatchSettingsApi, Outcome, api_failure};
use crate::shared::doc_edit::{self, Policy};

struct Assignment {
    steps: Vec<PathStep>,
    path: String,
    value: Value,
}

pub(super) async fn execute<B: BatchSettingsApi>(
    backend: &B,
    json: bool,
    http_base: &str,
    args: &[String],
) -> Outcome {
    let parsed = match parse_assignments(args) {
        Ok(parsed) => parsed,
        Err(message) => return Outcome::usage(&message),
    };
    let (schema, mut current) = match fetch_catalog_once(backend, http_base).await {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };
    if !current.values.is_object()
        || current
            .problems
            .iter()
            .any(|problem| problem.path.is_none())
    {
        return Outcome::usage("无法可靠读取配置文档，请先运行 `wing config doctor`");
    }
    let assignments = match plan_assignments(&schema.root, &current.values, parsed) {
        Ok(assignments) => assignments,
        Err(message) => return Outcome::usage(&message),
    };
    let mut paths = Vec::with_capacity(assignments.len());
    for (index, assignment) in assignments.into_iter().enumerate() {
        if let Err(message) = doc_edit::set_path(
            &mut current.values,
            &assignment.steps,
            assignment.value,
            Policy::Strict,
        ) {
            return Outcome::usage(&assignment_error(index, &assignment.path, &message));
        }
        paths.push(assignment.path);
    }

    let request = SettingsSetRequest {
        base: Some(current.fingerprint),
        document: current.values,
    };
    match backend.set_once(&request).await {
        Ok(response) => {
            let stdout = format_write_response(&response, None, json);
            if response.ok {
                Outcome::ok(stdout)
            } else {
                Outcome::refused(stdout)
            }
        }
        Err(error) => save_failure(&error, http_base, &paths),
    }
}

type ParsedAssignment<'a> = (&'a str, Vec<PathStep>, &'a str);

fn parse_assignments(args: &[String]) -> Result<Vec<ParsedAssignment<'_>>, String> {
    let (pairs, remainder) = args.as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() {
        return Err("至少指定一组 `--set <PATH> <VALUE>`".to_string());
    }
    pairs
        .iter()
        .enumerate()
        .map(|(index, [path, value])| {
            let path = path.as_str();
            let steps =
                write_steps(path).map_err(|message| assignment_error(index, path, &message))?;
            Ok((path, steps, value.as_str()))
        })
        .collect()
}

fn plan_assignments(
    root: &SettingNode,
    document: &Value,
    parsed: Vec<ParsedAssignment<'_>>,
) -> Result<Vec<Assignment>, String> {
    let mut seen = HashMap::new();
    parsed
        .into_iter()
        .enumerate()
        .map(|(index, (input_path, steps, raw))| {
            let steps = normalize_steps(root, steps)
                .map_err(|message| assignment_error(index, input_path, &message))?;
            let path = doc_edit::format_path(&steps);
            let value = plan_value(root, document, &steps, raw)
                .map_err(|message| assignment_error(index, &path, &message))?;
            if let Some(previous) = seen.insert(path.clone(), index + 1) {
                return Err(assignment_error(
                    index,
                    &path,
                    &format!("与第 {previous} 项重复"),
                ));
            }
            Ok(Assignment { steps, path, value })
        })
        .collect()
}

fn plan_value(
    root: &SettingNode,
    document: &Value,
    steps: &[PathStep],
    raw: &str,
) -> Result<Value, String> {
    use PathStep::{Index, Key};

    let expected = match steps {
        [Key(providers), Index(_), Key(models), Index(_), Key(id)]
            if providers == "providers" && models == "models" && id == "id" =>
        {
            SettingKind::Str
        }
        [Key(agents), Index(_), Key(model)] if agents == "agents" && model == "model" => {
            SettingKind::Str
        }
        [Key(images), Key(max_bytes)] if images == "images" && max_bytes == "max_bytes" => {
            SettingKind::Int
        }
        _ => {
            return Err(
                "只支持 providers[i].models[j].id、agents[k].model 和 images.max_bytes".to_string(),
            );
        }
    };
    let parent = doc_edit::get_path(document, &steps[..steps.len() - 1]);
    if !matches!(parent, Some(Value::Object(_)))
        && !(expected == SettingKind::Int && parent.is_none())
    {
        return Err("父对象无效或列表下标越界，请核对当前配置".to_string());
    }
    let node = require_node(root, document, steps)?;
    if !node.editable || node.secret || node.apply == ApplyScope::Readonly || node.kind != expected
    {
        return Err("设置目录中该字段的类型、密文或可编辑性不支持批量赋值".to_string());
    }
    coerce_value(node, raw)
}

fn assignment_error(index: usize, path: &str, message: &str) -> String {
    format!("第 {} 项 `{path}`：{message}", index + 1)
}

fn save_failure(error: &ApiClientError, http_base: &str, paths: &[String]) -> Outcome {
    if error.is_conflict() {
        return Outcome::failure(3, "wing config error: 发生配置指纹冲突，本批未覆盖配置。请重新读取配置并核对所有路径和列表下标。\n".to_string());
    }
    let (code, _) = api_failure(error, http_base, "保存配置失败");
    let message = match error {
        ApiClientError::Transport(source) if source.is_builder() => {
            "无法构造批量保存请求".to_string()
        }
        ApiClientError::Transport(source) if source.is_connect() && !source.is_timeout() => {
            format!("无法连接网关（{http_base}）：先运行 wing start")
        }
        ApiClientError::Api { status: 404, .. } => "网关不提供该配置端点（HTTP 404）".to_string(),
        ApiClientError::Api {
            status: status @ (400 | 401 | 403 | 405 | 422),
            ..
        } => {
            format!("网关拒绝批量保存（HTTP {status}）")
        }
        _ if error.is_setup_mode() => {
            "网关处于修复模式：只有本机（loopback）客户端可以读写设置".to_string()
        }
        _ => {
            let mut message = format!(
                "批量保存结果未知，配置可能已写入。请核对全部 {} 项：\n",
                paths.len()
            );
            for path in paths {
                message.push_str(&format!("  · {path}\n"));
            }
            message.push_str("先用 `wing config list --json` 核对当前 rows 中的 path、value、overridden，以及对应 Provider 和 Agent 的名称与下标，再决定是否重试。当前值无法确认是哪次保存造成的。若缺行、存在 problems 或列表已重排，结果仍未知。");
            message
        }
    };
    Outcome::failure(code, format!("wing config error: {message}\n"))
}
