//! Lossless JSON checks shared by the settings client and its editors.

use serde::de::Error;
use serde_json::Value;

use crate::models::{
    PathStep, SettingKind, SettingNode, SettingProblem, SettingsGetResponse, parse_path,
};

/// The gateway validates numeric booleans against the original decimal. Never
/// turn a rejected value into a valid one by echoing a rounded JSON number.
pub fn invalid_bool_path<'a>(
    catalog: &SettingNode,
    problem: &'a SettingProblem,
) -> Option<&'a str> {
    let path = problem.path.as_deref()?;
    (problem.kind == "invalid_value" && catalog.node_at(path)?.kind == SettingKind::Bool)
        .then_some(path)
}

pub(crate) fn decode_settings(
    raw: &[u8],
    repair_catalog: Option<&SettingNode>,
) -> serde_json::Result<SettingsGetResponse> {
    let invalid = || serde_json::Error::custom("设置无法解码，请直接编辑 config.yaml");
    let raw = std::str::from_utf8(raw).map_err(|_| invalid())?;
    let mut state: SettingsGetResponse = serde_json::from_str(raw).map_err(|_| invalid())?;
    check_setting_tokens(raw, |path, text| {
        let [PathStep::Key(key), steps @ ..] = path else {
            return Ok(());
        };
        if key != "values" {
            return Ok(());
        }
        check_number(&mut state.values, steps, text, || {
            repair_catalog
                .is_some_and(|catalog| {
                    state
                        .problems
                        .iter()
                        .filter_map(|p| invalid_bool_path(catalog, p))
                        .filter_map(parse_path)
                        .any(|repair| repair == steps)
                })
                .then(|| Value::String(text.to_owned()))
        })
    })?;
    Ok(state)
}

fn check_number(
    values: &mut Value,
    path: &[PathStep],
    original: &str,
    repair: impl FnOnce() -> Option<Value>,
) -> serde_json::Result<()> {
    let value = path.iter().try_fold(values, |value, step| match step {
        PathStep::Key(key) => value.get_mut(key),
        PathStep::Index(index) => value.get_mut(*index),
        _ => None,
    });
    if let Some(value @ Value::Number(_)) = value {
        let encoded = value.to_string();
        if original == encoded || same_decimal(original, &encoded) {
            return Ok(());
        }
        if let Some(replacement) = repair() {
            *value = replacement;
            return Ok(());
        }
    }
    Err(serde_json::Error::custom(
        "数字无法无损保存，请直接编辑 config.yaml",
    ))
}

/// Decode an editor's JSON input without rounding numeric settings.
pub fn parse_setting_json(raw: &str) -> serde_json::Result<Value> {
    parse_checked_json(raw, |_| None)
}

pub(crate) fn parse_checked_json(
    raw: &str,
    repair: impl Fn(&str) -> Option<Value>,
) -> serde_json::Result<Value> {
    let mut value = serde_json::from_str(raw).map_err(|error| {
        // A private serde_json wrapper can cause a data error quoting its value.
        if error.is_data() {
            serde_json::Error::custom("设置值无法安全解码")
        } else {
            error
        }
    })?;
    check_setting_tokens(raw, |path, text| {
        check_number(&mut value, path, text, || repair(text))
    })?;
    Ok(value)
}

/// Walk tokens in already decoded JSON. Exact keys and indices keep a rejected
/// boolean from exempting siblings or lookalike keys inside a free-form map.
fn check_setting_tokens(
    raw: &str,
    mut check_number: impl FnMut(&[PathStep], &str) -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    use std::sync::LazyLock;
    static TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#""(?:[^"\\]|\\.)*"|-?[0-9][0-9.eE+-]*|[\[\]{},]"#).unwrap()
    });
    let mut path = Vec::new();
    for token in TOKENS.find_iter(raw) {
        let text = token.as_str();
        match text.as_bytes()[0] {
            b'{' => path.push(PathStep::Key(String::new())),
            b'[' => path.push(PathStep::Index(0)),
            b'}' | b']' => {
                path.pop();
            }
            b',' => {
                if let Some(PathStep::Index(i)) = path.last_mut() {
                    *i += 1;
                }
            }
            b'"' => {
                if !raw[token.end()..].trim_start().starts_with(':') {
                    continue;
                }
                let key = if text.contains('\\') {
                    serde_json::from_str::<String>(text)?
                } else {
                    text[1..text.len() - 1].to_owned()
                };
                if matches!(
                    key.as_str(),
                    "$serde_json::private::RawValue" | "$serde_json::private::Number"
                ) {
                    return Err(serde_json::Error::custom(
                        "对象含保留键，请直接编辑 config.yaml",
                    ));
                }
                if let Some(PathStep::Key(name)) = path.last_mut() {
                    *name = key;
                }
            }
            _ => check_number(&path, text)?,
        }
    }
    Ok(())
}

pub(crate) fn same_decimal(left: &str, right: &str) -> bool {
    // Preserve the YAML integer/float distinction and signed zero. No powers
    // of ten are materialized, even for extremely small exponents.
    fn parts(text: &str) -> Option<(bool, String, i64)> {
        let (mantissa, power) = match text.split_once(['e', 'E']) {
            Some((m, exp)) => (m, exp.parse::<i64>().ok()?),
            None if text.contains('.') => (text, 0),
            None => return None,
        };
        let magnitude = mantissa.trim_start_matches('-');
        let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
        let digits = format!("{whole}{fraction}");
        let trimmed = digits.trim_end_matches('0');
        let scale = if trimmed.is_empty() {
            0
        } else {
            power.checked_add(whole.len() as i64 - trimmed.len() as i64)?
        };
        Some((
            text.starts_with('-'),
            trimmed.trim_start_matches('0').into(),
            scale,
        ))
    }
    parts(left).is_some_and(|number| Some(number) == parts(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_edits_preserve_representable_numbers_and_quoted_text() {
        for text in [
            "1.00",
            "10e-1",
            "-0.0",
            "-12.34500E+2",
            "1e-7",
            "9007199254740993",
        ] {
            assert_eq!(
                parse_setting_json(text).unwrap(),
                serde_json::from_str::<Value>(text).unwrap()
            );
        }
        let message = r#"{"key1":"quoted \"1.00000000000000001\" and 1e-500","x":"$serde_json::private::RawValue"}"#;
        assert_eq!(
            parse_setting_json(message).unwrap(),
            serde_json::from_str::<Value>(message).unwrap()
        );
    }

    #[test]
    fn numeric_tokens_follow_escaped_keys_and_nested_array_indices() {
        let raw = r#"{"a\u002Eb[1]": [true, ",1e-500", [{"\"": 0.125}, null], 0.01e2]}"#;
        let value = parse_setting_json(raw).unwrap();
        assert_eq!(value["a.b[1]"][2][0]["\""], 0.125);
        assert_eq!(value["a.b[1]"][3], 1.0);
        for token in ["0.125", "0.01e2"] {
            let err = parse_setting_json(&raw.replace(token, "1.0e-500")).unwrap_err();
            assert!(err.to_string().contains("直接编辑 config.yaml"));
        }
    }

    #[test]
    fn json_edits_reject_lossy_numbers_and_object_to_scalar_conversions() {
        for text in [
            "1.00000000000000001",
            "0.99999999999999999",
            "1.0e-500",
            "18446744073709551617",
            "0.12345678901234567890123456789",
            "-0.1e-500",
            "[1.00000000000000001]",
            r#"{"$serde_json::private::RawValue":"true"}"#,
            r#"{"\u0024serde_json::private::Number":"1"}"#,
        ] {
            let input = format!(r#"{{"other":"do-not-echo","nested":[{text}]}}"#);
            let error = parse_setting_json(&input).unwrap_err().to_string();
            assert!(!error.contains("do-not-echo"), "{error}");
        }
    }
}
