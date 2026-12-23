use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::Value;

use super::super::{
    catalog::{Kind, Node, Problem, child_path, clamp, extension_map, map_path, mask_extensions},
    input::{YamlKey, YamlMap, YamlValue},
};

pub(super) fn from_json(value: Value) -> YamlValue {
    match value {
        Value::Object(map) => YamlValue::Mapping(
            map.into_iter()
                .map(|(key, value)| (YamlKey::Text(key), from_json(value)))
                .collect(),
        ),
        Value::Array(list) => YamlValue::List(list.into_iter().map(from_json).collect()),
        value => YamlValue::Scalar(value),
    }
}

fn object(value: Option<&YamlValue>) -> Option<&YamlMap> {
    match value? {
        YamlValue::Mapping(map) => Some(map),
        _ => None,
    }
}

fn list(value: Option<&YamlValue>) -> Option<&[YamlValue]> {
    match value? {
        YamlValue::List(items) => Some(items),
        _ => None,
    }
}

fn field<'a>(value: Option<&'a YamlValue>, key: &str) -> Option<&'a YamlValue> {
    object(value)?.get(&YamlKey::Text(key.to_owned()))
}

fn text(value: &YamlValue) -> Option<&str> {
    match value {
        YamlValue::Scalar(Value::String(value)) => Some(value),
        _ => None,
    }
}

pub(super) struct Resolution {
    pub(super) value: YamlValue,
    pub(super) warnings: Vec<String>,
    pub(super) problems: Vec<Problem>,
}

pub(super) fn resolve(node: &Node, incoming: YamlValue, old: Option<&YamlValue>) -> Resolution {
    let mut notices = Notices::default();
    let value = resolve_node(node, incoming, Previous::Matched(old), "", &mut notices)
        .expect("root is not a secret");
    notices.dropped.append(&mut notices.positional);
    Resolution {
        value,
        warnings: notices.dropped,
        problems: notices.problems,
    }
}

#[derive(Default)]
struct Notices {
    dropped: Vec<String>,
    positional: Vec<String>,
    problems: Vec<Problem>,
}

#[derive(Clone, Copy)]
enum Previous<'a> {
    Matched(Option<&'a YamlValue>),
    Positional(&'a YamlValue, Option<&'static str>, bool),
    Shadow(Option<&'a YamlValue>),
}

impl<'a> Previous<'a> {
    fn previous(self) -> Option<&'a YamlValue> {
        match self {
            Self::Matched(value) | Self::Shadow(value) => value,
            Self::Positional(value, ..) => Some(value),
        }
    }

    fn child(self, value: Option<&'a YamlValue>) -> Self {
        match (self, value) {
            (Self::Shadow(_), _) => Self::Shadow(value),
            (Self::Positional(_, identity, has_identity), Some(value)) => {
                Self::Positional(value, identity, has_identity)
            }
            _ => Self::Matched(value),
        }
    }

    fn secret(self, path: &str, notices: &mut Notices) -> Option<YamlValue> {
        let path = clamp(path, 512);
        let value = self.previous();
        let has_value =
            value.is_some_and(|v| *v != YamlValue::Scalar(Value::Null) && text(v) != Some(""));
        match self {
            Self::Matched(_) => value.cloned(),
            Self::Shadow(_) => {
                if has_value {
                    notices.dropped.push(format!("无法确定 {path} 属于哪一项（列表结构变化且无法按身份配对），已移除该密钥，请重新填写"));
                }
                None
            }
            Self::Positional(_, identity, has_identity) => {
                if has_value {
                    let reason = match (identity, has_identity) {
                        (None, _) => "该列表没有身份字段".into(),
                        (Some(field), false) => format!("该项没有 {field}"),
                        (Some(field), true) => format!("该项的 {field} 与磁盘上的项不一致"),
                    };
                    notices.positional.push(format!("{path} 按位置保留了磁盘上的值（{reason}）——若这是重命名，无需处理；若是替换成了新的项，请重新填写该密钥"));
                }
                value.cloned()
            }
        }
    }
}

fn resolve_node(
    node: &Node,
    incoming: YamlValue,
    previous: Previous<'_>,
    path: &str,
    notices: &mut Notices,
) -> Option<YamlValue> {
    let value = match (node.kind, incoming) {
        (Kind::Secret, YamlValue::Scalar(Value::Null)) => return previous.secret(path, notices),
        (Kind::Object, YamlValue::Mapping(mut map)) => YamlValue::Mapping(
            node.children
                .iter()
                .filter_map(|child| {
                    let key = YamlKey::Text(child.key.clone());
                    let old = field(previous.previous(), &child.key);
                    let input = map.shift_remove(&key).or_else(|| {
                        (child.kind == Kind::Map && child.element.is_none())
                            .then(|| omitted_extension(previous.child(old)))
                            .flatten()
                    })?;
                    resolve_node(
                        child,
                        input,
                        previous.child(old),
                        &child_path(path, &child.key),
                        notices,
                    )
                    .map(|value| (key, value))
                })
                .collect(),
        ),
        (Kind::Map, YamlValue::Mapping(map)) => match &node.element {
            Some(element) => YamlValue::Mapping(
                map.into_iter()
                    .filter_map(|(key, input)| {
                        let YamlKey::Text(name) = &key else {
                            return None;
                        };
                        let old = field(previous.previous(), name);
                        resolve_node(
                            element,
                            input,
                            previous.child(old),
                            &map_path(path, name),
                            notices,
                        )
                        .map(|value| (key, value))
                    })
                    .collect(),
            ),
            None => YamlValue::Mapping(restore_extensions(map, previous, path, notices)),
        },
        (Kind::List, YamlValue::List(items)) => {
            let element = node.element.as_deref().expect("list element in catalog");
            let old = list(previous.previous()).unwrap_or_default();
            let identity = node.identity_field();
            let mut positions = HashMap::new();
            for (index, item) in old.iter().enumerate() {
                if let Some(id) = identity_of(identity, item) {
                    positions
                        .entry(id)
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(index));
                }
            }
            let matches = items
                .iter()
                .map(|item| {
                    identity_of(identity, item)
                        .and_then(|id| positions.get(id))
                        .copied()
                })
                .collect::<Vec<_>>();
            let consumed = matches
                .iter()
                .flatten()
                .flatten()
                .copied()
                .collect::<HashSet<_>>();
            let same_length = items.len() == old.len();
            YamlValue::List(
                items
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, item)| {
                        let pair = match matches[index] {
                            _ if matches!(previous, Previous::Shadow(_)) => {
                                Previous::Shadow(old.get(index))
                            }
                            Some(Some(position)) => previous.child(old.get(position)),
                            None if same_length && !consumed.contains(&index) => {
                                Previous::Positional(
                                    &old[index],
                                    identity,
                                    identity_of(identity, &item).is_some(),
                                )
                            }
                            _ => Previous::Shadow(old.get(index)),
                        };
                        resolve_node(element, item, pair, &format!("{path}[{index}]"), notices)
                    })
                    .collect(),
            )
        }
        (_, value) if node.key == "base_url" => {
            if let Some(old) = previous.previous().and_then(text)
                && let Some(new) = text(&value)
                && old != new
                && super::super::public_url(old) == new
            {
                return previous.secret(path, notices).or(Some(value));
            }
            value
        }
        (_, value) => value,
    };
    Some(value)
}

fn identity_of<'a>(field_name: Option<&str>, item: &'a YamlValue) -> Option<&'a str> {
    field(Some(item), field_name?)
        .and_then(text)
        .filter(|name| !name.is_empty())
}

fn extension_projection(map: &YamlMap) -> Value {
    mask_extensions(&extension_map(map), "", &mut Default::default())
}

fn omitted_extension(previous: Previous<'_>) -> Option<YamlValue> {
    let map = object(previous.previous())?;
    let visible = extension_projection(map);
    map.iter()
        .any(|(key, value)| contains_hidden(key, value, &visible))
        .then(|| YamlValue::Mapping(YamlMap::new()))
}

fn contains_hidden(key: &YamlKey, value: &YamlValue, visible: &Value) -> bool {
    let YamlKey::Text(key) = key else { return true };
    let Some(projected) = visible.get(key) else {
        return true;
    };
    *value != from_json(projected.clone())
}

fn restore_extensions(
    mut incoming: YamlMap,
    previous: Previous<'_>,
    path: &str,
    notices: &mut Notices,
) -> YamlMap {
    let Some(old) = object(previous.previous()) else {
        return incoming;
    };
    let visible = extension_projection(old);
    for (key, value) in old {
        if !contains_hidden(key, value, &visible) {
            continue;
        }
        let Some(preserved) = previous.child(Some(value)).secret(path, notices) else {
            continue;
        };
        if let YamlKey::Text(key_name) = key
            && key_name == "thinking"
            && let Some(old_thinking) = object(Some(&preserved))
        {
            let visible_thinking = visible.get("thinking").and_then(Value::as_object);
            let replacement = incoming
                .entry(key.clone())
                .or_insert_with(|| YamlValue::Mapping(YamlMap::new()));
            if let YamlValue::Mapping(replacement) = replacement {
                for (nested, value) in old_thinking {
                    if !matches!(nested, YamlKey::Text(name) if visible_thinking.is_some_and(|map| map.contains_key(name)))
                    {
                        replacement
                            .entry(nested.clone())
                            .or_insert_with(|| value.clone());
                    }
                }
            } else {
                notices.problems.push(Problem::field(
                    &child_path(path, "thinking"),
                    "conflict",
                    "Changing this mapping to a scalar or list would remove hidden settings",
                ));
            }
        } else {
            incoming.entry(key.clone()).or_insert(preserved);
        }
    }
    incoming
}

pub(super) fn with_extras(
    root: &Node,
    mut document: YamlValue,
    old: Option<&YamlValue>,
) -> Result<YamlValue, Problem> {
    let mut leftovers = Vec::new();
    graft(root, old, Some(&mut document), &mut leftovers)?;
    let YamlValue::Mapping(map) = &mut document else {
        unreachable!("settings request is a mapping")
    };
    for (key, value) in leftovers {
        if root.children.iter().any(|child| child.key == key) {
            return Err(collision());
        }
        insert_extra(map, key, value)?;
    }
    Ok(document)
}

fn graft<'a>(
    node: &Node,
    old: Option<&'a YamlValue>,
    new: Option<&mut YamlValue>,
    leftovers: &mut Vec<(String, &'a YamlValue)>,
) -> Result<(), Problem> {
    match (node.kind, old, new) {
        (Kind::Object, Some(YamlValue::Mapping(old)), new) => {
            let mut map = match new {
                Some(YamlValue::Mapping(map)) => Some(map),
                _ => None,
            };
            for (key, value) in old {
                if let YamlKey::Text(name) = key
                    && let Some(child) = node.children.iter().find(|child| &child.key == name)
                {
                    graft(
                        child,
                        Some(value),
                        map.as_deref_mut().and_then(|map| map.get_mut(key)),
                        leftovers,
                    )?;
                } else {
                    let name = match key {
                        YamlKey::Text(name) | YamlKey::Scalar { text: name, .. } => name.clone(),
                        YamlKey::Unsupported => return Err(unwritable()),
                    };
                    if node.children.iter().any(|child| child.key == name) {
                        return Err(collision());
                    }
                    if let Some(map) = &mut map {
                        insert_extra(map, name, value)?;
                    } else {
                        leftovers.push((name, value));
                    }
                }
            }
        }
        (Kind::List, Some(YamlValue::List(old)), new) => {
            let element = node.element.as_deref().expect("list element in catalog");
            let mut list = match new {
                Some(YamlValue::List(items)) => Some(items),
                _ => None,
            };
            for (index, item) in old.iter().enumerate() {
                graft(
                    element,
                    Some(item),
                    list.as_deref_mut().and_then(|items| items.get_mut(index)),
                    leftovers,
                )?;
            }
        }
        (Kind::Map, Some(YamlValue::Mapping(old)), new) if node.element.is_some() => {
            let element = node.element.as_deref().expect("typed map element");
            let mut map = match new {
                Some(YamlValue::Mapping(map)) => Some(map),
                _ => None,
            };
            for (key, value) in old {
                graft(
                    element,
                    Some(value),
                    map.as_deref_mut().and_then(|map| map.get_mut(key)),
                    leftovers,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn insert_extra(map: &mut YamlMap, key: String, value: &YamlValue) -> Result<(), Problem> {
    match map.entry(YamlKey::Text(key)) {
        indexmap::map::Entry::Vacant(entry) => {
            entry.insert(value.clone());
            Ok(())
        }
        indexmap::map::Entry::Occupied(_) => Err(collision()),
    }
}

fn collision() -> Problem {
    let mut problem = unwritable();
    problem.hint = Some("请手工整理 config.yaml 中保存后会重名的未知键，再重试");
    problem
}

pub(super) fn unwritable() -> Problem {
    let mut problem = Problem::document("设置无法无损写入 YAML，配置文件未修改");
    problem.hint = Some("请检查本次编辑的值和 config.yaml 的自定义键，再重试");
    problem
}

#[derive(Default)]
pub(super) struct Changes {
    pub(super) changed: Vec<String>,
    pub(super) restart_required: Vec<String>,
}

pub(super) fn changes(node: &Node, old: Option<&Value>, new: &Value) -> Changes {
    let mut changes = Changes::default();
    diff(node, old, Some(new), "", &mut changes);
    changes
}

fn diff(node: &Node, old: Option<&Value>, new: Option<&Value>, path: &str, out: &mut Changes) {
    let is_map = node.kind == Kind::Map && node.element.is_some();
    let container = node.kind == Kind::Object || node.kind == Kind::List || is_map;
    let map = |value: Option<&Value>| value.is_none_or(Value::is_object);
    let list = |value: Option<&Value>| value.is_none_or(Value::is_array);
    match node.kind {
        Kind::Object if map(old) && map(new) => {
            for child in &node.children {
                diff(
                    child,
                    old.and_then(|v| v.get(&child.key)),
                    new.and_then(|v| v.get(&child.key)),
                    &child_path(path, &child.key),
                    out,
                );
            }
        }
        Kind::Map if is_map && map(old) && map(new) => {
            let keys = old
                .into_iter()
                .chain(new)
                .filter_map(Value::as_object)
                .flat_map(|v| v.keys())
                .collect::<BTreeSet<_>>();
            let element = node.element.as_deref().expect("typed map element");
            for key in keys {
                diff(
                    element,
                    old.and_then(|v| v.get(key)),
                    new.and_then(|v| v.get(key)),
                    &map_path(path, key),
                    out,
                );
            }
        }
        Kind::List if list(old) && list(new) => {
            let old = old
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let new = new
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let element = node.element.as_deref().expect("list element in catalog");
            for n in 0..old.len().max(new.len()) {
                diff(
                    element,
                    old.get(n),
                    new.get(n),
                    &format!("{path}[{n}]"),
                    out,
                );
            }
        }
        _ if old != new => {
            out.changed.push(path.to_owned());
            if !container && node.apply == "restart" {
                out.restart_required.push(path.to_owned());
            }
        }
        _ => {}
    }
}
