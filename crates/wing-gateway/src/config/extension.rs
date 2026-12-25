use std::collections::HashMap;

use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};

use super::{catalog::extension_key, input::YamlValue};

const GRAPH: &str = "$wing::extension_graph";

// Inline values contain only JSON scalars or one container of scalars. A graph envelope cannot collide with them.
pub(super) fn project(value: &YamlValue) -> Option<Value> {
    let scalar = |value: &YamlValue| match value.get() {
        YamlValue::Scalar(value) => Some(value.clone()),
        _ => None,
    };
    let inline = match value.get() {
        YamlValue::Scalar(_) => return scalar(value),
        YamlValue::List(items) => items
            .iter()
            .map(scalar)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        YamlValue::Mapping(map) => map
            .iter()
            .map(|(key, item)| Some((extension_key(key)?, scalar(item)?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .filter(|result| result.len() == map.len())
            .map(Value::Object),
        _ => None,
    };
    inline.or_else(|| {
        let mut nodes = Vec::new();
        let mut seen = HashMap::new();
        let root = record(value, &mut nodes, &mut seen)?;
        Some(json!([GRAPH, Graph { root, nodes }]))
    })
}

#[derive(Deserialize, Serialize)]
struct Graph {
    root: usize,
    nodes: Vec<Node>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Node {
    Scalar(Value),
    Integer(String),
    RecursiveAlias,
    List(Vec<usize>),
    Map(indexmap::IndexMap<String, usize>),
}

fn record(
    value: &YamlValue,
    nodes: &mut Vec<Node>,
    seen: &mut HashMap<usize, usize>,
) -> Option<usize> {
    stacker::maybe_grow(64 * 1024, 1024 * 1024, || {
        let id = value.shared_id();
        if let Some(existing) = id.and_then(|id| seen.get(&id)) {
            return Some(*existing);
        }
        let node = match value.get() {
            YamlValue::Scalar(value) => Node::Scalar(value.clone()),
            YamlValue::RawScalar(text) => Node::Integer(decimal(text)?),
            YamlValue::RecursiveAlias(_) => Node::RecursiveAlias,
            YamlValue::List(items) => Node::List(
                items
                    .iter()
                    .map(|value| record(value, nodes, seen))
                    .collect::<Option<_>>()?,
            ),
            YamlValue::Mapping(map) => {
                let mut edges = indexmap::IndexMap::new();
                for (key, value) in map {
                    let key = extension_key(key)?;
                    if edges.insert(key, record(value, nodes, seen)?).is_some() {
                        return None;
                    }
                }
                Node::Map(edges)
            }
            _ => return None,
        };
        let index = nodes.len();
        nodes.push(node);
        if let Some(id) = id {
            seen.insert(id, index);
        }
        Some(index)
    })
}

pub(super) fn decimal(text: &str) -> Option<String> {
    let negative = text.starts_with('-');
    let unsigned = text.trim_start_matches(['+', '-']).replace('_', "");
    let (digits, radix) = if let Some(hex) = unsigned.strip_prefix("0x") {
        (hex, 16)
    } else if let Some(binary) = unsigned.strip_prefix("0b") {
        (binary, 2)
    } else if unsigned.starts_with('0') && unsigned.len() > 1 {
        (unsigned.as_str(), 8)
    } else {
        (unsigned.as_str(), 10)
    };
    let magnitude = num_bigint::BigUint::parse_bytes(digits.as_bytes(), radix)?;
    Some(format!(
        "{}{magnitude}",
        if negative && magnitude != 0_u32.into() {
            "-"
        } else {
            ""
        }
    ))
}

pub(crate) struct WireValue<'a>(pub &'a Value);

impl Serialize for WireValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some([marker, graph]) = self.0.as_array().map(Vec::as_slice)
            && marker.as_str() == Some(GRAPH)
            && graph.is_object()
        {
            let graph = Graph::deserialize(graph).map_err(serde::ser::Error::custom)?;
            let mut output = String::new();
            write_node(&graph, &mut output).map_err(serde::ser::Error::custom)?;
            let raw = RawValue::from_string(output).map_err(serde::ser::Error::custom)?;
            raw.serialize(serializer)
        } else {
            self.0.serialize(serializer)
        }
    }
}

fn write_node(graph: &Graph, output: &mut String) -> Result<(), &'static str> {
    use std::fmt::Write;

    enum Step<'a> {
        Node(usize),
        List(std::slice::Iter<'a, usize>, bool),
        Map(indexmap::map::Iter<'a, String, usize>, bool),
    }
    let mut pending = vec![Step::Node(graph.root)];
    while let Some(step) = pending.pop() {
        match step {
            Step::Node(index) => match &graph.nodes[index] {
                Node::Scalar(value) => write!(output, "{value}").expect("write to String"),
                Node::Integer(value) => {
                    if value.trim_start_matches('-').len()
                        > crate::provider::token_count::MAX_DIGITS
                    {
                        return Err("upstream integer exceeds Python's decimal conversion limit");
                    }
                    output.push_str(value);
                }
                Node::RecursiveAlias => {
                    return Err("recursive YAML extension cannot be serialized as provider JSON");
                }
                Node::List(items) => {
                    output.push('[');
                    pending.push(Step::List(items.iter(), true));
                }
                Node::Map(map) => {
                    output.push('{');
                    pending.push(Step::Map(map.iter(), true));
                }
            },
            Step::List(mut edges, first) => {
                if let Some(&edge) = edges.next() {
                    if !first {
                        output.push(',');
                    }
                    pending.push(Step::List(edges, false));
                    pending.push(Step::Node(edge));
                } else {
                    output.push(']');
                }
            }
            Step::Map(mut edges, first) => {
                if let Some((key, &edge)) = edges.next() {
                    if !first {
                        output.push(',');
                    }
                    write!(output, "{}:", Value::String(key.clone())).expect("write to String");
                    pending.push(Step::Map(edges, false));
                    pending.push(Step::Node(edge));
                } else {
                    output.push('}');
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct WireThinking<'a>(pub &'a serde_json::Map<String, Value>);

impl Serialize for WireThinking<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            map.serialize_entry(key, &WireValue(value))?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::input::yaml;

    #[test]
    fn deep_shared_values_remain_stack_safe_and_opaque_to_user_markers() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let depth = 4096;
                let number = "18446744073709551617";
                let source = format!(
                    "origin: &origin {}{number}{}\nvalues: [*origin, *origin]",
                    "[".repeat(depth),
                    "]".repeat(depth)
                );
                let (doc, non_string) = yaml(source.as_bytes()).unwrap();
                assert!(!non_string);
                assert_eq!(doc, yaml(source.as_bytes()).unwrap().0);
                let YamlValue::Mapping(fields) = doc else {
                    panic!("mapping expected")
                };
                let value = &fields[&crate::config::input::YamlKey::Text("values".into())];
                let projected = project(value).unwrap();
                let expected = format!(
                    "[{0}{number}{1},{0}{number}{1}]",
                    "[".repeat(depth),
                    "]".repeat(depth)
                );
                assert_eq!(
                    serde_json::to_string(&WireValue(&projected)).unwrap(),
                    expected
                );

                let internal_shape =
                    format!("[{GRAPH:?}, {{root: 0, nodes: [{{integer: '99'}}]}}]");
                let (value, _) = yaml(internal_shape.as_bytes()).unwrap();
                let encoded = serde_json::to_string(&WireValue(&project(&value).unwrap())).unwrap();
                let actual: Value = serde_json::from_str(&encoded).unwrap();
                assert_eq!(
                    actual,
                    json!([GRAPH, {"root":0, "nodes":[{"integer":"99"}]}])
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
