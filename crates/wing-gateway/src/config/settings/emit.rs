use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
};

use serde_json::Value;

use super::{
    super::{
        catalog::{Kind, Node, Problem},
        input::{Tag, YamlKey, YamlValue, yaml, yaml_scalar},
    },
    document::unwritable,
};

pub(super) fn prepare(root: &Node, value: &YamlValue) -> Result<Vec<u8>, Problem> {
    let YamlValue::Mapping(map) = value else {
        return Err(unwritable());
    };
    let mut output = Emitter {
        output: "# wing-agent configuration — $WING_HOME/core/config.yaml\n".into(),
        aliases: aliases(value),
        anchors: HashMap::new(),
        next_anchor: 0,
    };
    let mut section = None;
    for child in &root.children {
        if let Some(name) = child.section.as_deref()
            && section != Some(name)
        {
            section = Some(name);
            let prefix = format!("# ── {name} ");
            writeln!(
                output.output,
                "\n{prefix}{}",
                "─".repeat(64_usize.saturating_sub(prefix.chars().count()))
            )
            .expect("write to a string");
        }
        let key = YamlKey::Text(child.key.clone());
        output.field(&key, Some(child), map.get(&key), Layout::default())?;
    }
    for (key, value) in map {
        if !matches!(key, YamlKey::Text(name) if root.children.iter().any(|child| &child.key == name))
        {
            output.extra(key, value, Layout::default())?;
        }
    }
    if map.is_empty() {
        output.output.push_str("{}\n");
    }
    let bytes = output.output.into_bytes();
    if !matches!(yaml(&bytes), Ok((parsed, false)) if parsed == *value) {
        return Err(unwritable());
    }
    Ok(bytes)
}

#[derive(Default)]
struct Aliases {
    repeated: HashSet<usize>,
    names: HashSet<String>,
    recursive: HashSet<String>,
}

fn aliases(root: &YamlValue) -> Aliases {
    let mut seen = HashSet::new();
    let mut aliases = Aliases::default();
    let mut pending = vec![root];
    while let Some(value) = pending.pop() {
        if let Some(id) = value.shared_id()
            && !seen.insert(id)
        {
            aliases.repeated.insert(id);
            continue;
        }
        if let Some(anchor) = value.anchor() {
            aliases.names.insert(anchor.to_owned());
        }
        match value.get() {
            YamlValue::List(items) => pending.extend(items),
            YamlValue::Mapping(map) => pending.extend(map.values()),
            YamlValue::Tagged(_, value) => pending.push(value),
            YamlValue::RecursiveAlias(anchor) => {
                aliases.recursive.insert(anchor.clone());
            }
            _ => (),
        }
    }
    aliases
}

#[derive(Clone, Copy)]
struct Layout {
    indent: usize,
    commented: bool,
    defaults: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            indent: 0,
            commented: false,
            defaults: true,
        }
    }
}

impl Layout {
    fn nested(self) -> Self {
        Self {
            indent: self.indent + 2,
            ..self
        }
    }
}

struct Emitter {
    output: String,
    aliases: Aliases,
    anchors: HashMap<usize, String>,
    next_anchor: usize,
}

impl Emitter {
    fn line(&mut self, text: &str, layout: Layout) {
        self.output.extend(std::iter::repeat_n(' ', layout.indent));
        if layout.commented {
            self.output.push_str("# ");
        }
        self.output.push_str(text);
        self.output.push('\n');
    }

    fn field(
        &mut self,
        key: &YamlKey,
        node: Option<&Node>,
        value: Option<&YamlValue>,
        layout: Layout,
    ) -> Result<(), Problem> {
        if let Some(value) = value {
            let key = match key {
                YamlKey::Text(text) => quoted(text),
                YamlKey::Scalar { yaml, .. } => yaml.clone(),
                YamlKey::Unsupported => return Err(unwritable()),
            };
            let key = if key.chars().count() > 1024 {
                self.line(&format!("? {key}"), layout);
                ":".to_owned()
            } else {
                format!("{key}:")
            };
            self.value(&key, node, value, layout)
        } else if let Some(node) = node
            && layout.defaults
            && node.has_default
            && let Some(value) = default_value(node)
        {
            self.field(
                key,
                Some(node),
                Some(&value),
                Layout {
                    commented: true,
                    ..layout
                },
            )
        } else {
            Ok(())
        }
    }

    fn value(
        &mut self,
        prefix: &str,
        node: Option<&Node>,
        value: &YamlValue,
        layout: Layout,
    ) -> Result<(), Problem> {
        stacker::maybe_grow(64 * 1024, 1024 * 1024, || {
            let original_anchor = value
                .anchor()
                .filter(|anchor| self.aliases.recursive.contains(*anchor));
            if let Some(id) = value
                .shared_id()
                .filter(|id| original_anchor.is_some() || self.aliases.repeated.contains(id))
            {
                if let Some(anchor) = self.anchors.get(&id) {
                    self.line(&format!("{prefix} *{anchor}"), layout);
                    return Ok(());
                }
                let anchor = match original_anchor {
                    Some(name) => name.to_owned(),
                    None => loop {
                        self.next_anchor += 1;
                        let name = format!("id{}", self.next_anchor);
                        if !self.aliases.names.contains(&name) {
                            break name;
                        }
                    },
                };
                let prefix = format!("{prefix} &{anchor}");
                self.anchors.insert(id, anchor);
                self.write_value(&prefix, node, value.get(), layout)
            } else {
                self.write_value(prefix, node, value.get(), layout)
            }
        })
    }

    fn write_value(
        &mut self,
        prefix: &str,
        node: Option<&Node>,
        value: &YamlValue,
        layout: Layout,
    ) -> Result<(), Problem> {
        let body = match value {
            YamlValue::Scalar(Value::String(text)) => quoted(text),
            YamlValue::Scalar(value) => yaml_scalar(value),
            YamlValue::RawScalar(raw) => raw.clone(),
            YamlValue::List(list) if list.is_empty() => "[]".into(),
            YamlValue::Mapping(map) if map.is_empty() => "{}".into(),
            YamlValue::List(list) => {
                self.line(prefix, layout);
                let element = node.and_then(|node| node.element.as_deref());
                for (index, item) in list.iter().enumerate() {
                    self.value(
                        "-",
                        element,
                        item,
                        Layout {
                            defaults: layout.defaults && index == 0,
                            ..layout.nested()
                        },
                    )?;
                }
                return Ok(());
            }
            YamlValue::Mapping(map) => {
                self.line(prefix, layout);
                return self.map(node, map, layout.nested());
            }
            YamlValue::Tagged(tag, value) => {
                let tag = match tag {
                    Tag::Binary => "!!binary",
                    Tag::Timestamp => "!!timestamp",
                    Tag::Set => "!!set",
                    Tag::Omap | Tag::Pairs => {
                        let mut problem = unwritable();
                        problem.hint = Some(
                            "请在 config.yaml 中查找 !!omap 或 !!pairs，手工改写为普通 YAML 列表或映射后重试",
                        );
                        return Err(problem);
                    }
                };
                return self.value(&format!("{prefix} {tag}"), None, value, layout);
            }
            YamlValue::RecursiveAlias(anchor) => format!("*{anchor}"),
            YamlValue::Merge | YamlValue::Shared(_) => return Err(unwritable()),
        };
        self.line(&format!("{prefix} {body}"), layout);
        Ok(())
    }

    fn map(
        &mut self,
        node: Option<&Node>,
        map: &super::super::input::YamlMap,
        layout: Layout,
    ) -> Result<(), Problem> {
        if let Some(node) = node.filter(|node| node.kind == Kind::Object) {
            for child in &node.children {
                let key = YamlKey::Text(child.key.clone());
                self.field(&key, Some(child), map.get(&key), layout)?;
            }
            for (key, value) in map {
                if !matches!(key, YamlKey::Text(name) if node.children.iter().any(|child| &child.key == name))
                {
                    self.extra(key, value, layout)?;
                }
            }
        } else {
            let element = node.and_then(|node| node.element.as_deref());
            for (key, value) in map {
                self.field(
                    key,
                    element,
                    Some(value),
                    Layout {
                        defaults: false,
                        ..layout
                    },
                )?;
            }
        }
        Ok(())
    }

    fn extra(&mut self, key: &YamlKey, value: &YamlValue, layout: Layout) -> Result<(), Problem> {
        self.line(
            "# unknown key (not recognized by this wing version)",
            layout,
        );
        self.field(key, None, Some(value), layout)
    }
}

fn default_value(node: &Node) -> Option<YamlValue> {
    match node.kind {
        Kind::Object => Some(YamlValue::Mapping(
            node.children
                .iter()
                .filter_map(|child| {
                    if !child.has_default {
                        return None;
                    }
                    default_value(child).map(|value| (YamlKey::Text(child.key.clone()), value))
                })
                .collect(),
        )),
        Kind::List if node.default.is_null() => Some(YamlValue::List(Vec::new())),
        _ if !node.default.is_null() => Some(YamlValue::from_json(node.default.clone())),
        _ => None,
    }
}

fn quoted(text: &str) -> String {
    let mut bytes = text.bytes();
    if bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_./:@+-".contains(&b))
        && !matches!(
            text.to_ascii_lowercase().as_str(),
            "null" | "true" | "false" | "yes" | "no" | "on" | "off"
        )
        && !text.ends_with(':')
    {
        return text.to_owned();
    }
    let json = Value::String(text.to_owned()).to_string();
    let mut escaped = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '\u{007f}'..='\u{009f}' | '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}' => {
                write!(escaped, "\\u{:04x}", u32::from(ch)).expect("write to a string");
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}
