//! Check both catalogs before CLI and TUI rendering of Memory defaults.

use serde_json::Value;
use wing_api_client::models::SettingNode;

#[test]
fn memory_settings_wire_round_trip() {
    for raw in [
        include_str!("fixtures/memory_settings_wire.json"),
        include_str!("fixtures/v010/memory_settings_wire.json"),
    ] {
        let memory: SettingNode = serde_json::from_str(raw).unwrap();
        let mut original: Value = serde_json::from_str(raw).unwrap();
        let dream = memory.node_at("memory.dream_idle_seconds").unwrap();
        assert!(dream.has_default && dream.nullable && dream.exclusive_min);
        assert_eq!(dream.default, None);
        assert_eq!(dream.min, Some(0.0));
        let index = memory.node_at("memory.index_history").unwrap();
        assert!(index.has_default && !index.nullable);
        assert_eq!(index.default, Some(Value::Bool(false)));
        // The declared lower bound is an f64. Go serializes zero as 0.
        let bound = &mut original["children"][0]["min"];
        assert_eq!(bound.as_f64(), Some(0.0));
        *bound = Value::from(0.0);
        assert_eq!(serde_json::to_value(memory).unwrap(), original);
    }
}
