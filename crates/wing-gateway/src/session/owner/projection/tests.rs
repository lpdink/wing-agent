use super::*;

#[test]
fn session_projection_estimates_cold_tool_and_image_content() {
    let plain = object(json!({"role":"assistant","content":"text"}));
    let tool_calls = object(json!({"role":"assistant","content":"text","tool_calls":[
        {"id":"one","name":"Read","arguments":{"path":"note.txt"}},
        {"id":"two","name":"Read","arguments":{"path":"other.txt"}}
    ]}));
    let tool_result = object(json!({"role":"tool","tool_call_id":"two","content":"text"}));
    let mut image = tool_result.clone();
    image.insert("media".into(), json!([{"width":100,"height":150}]));
    assert!(estimate(&tool_calls) > estimate(&plain));
    assert_eq!(estimate(&image), estimate(&tool_result) + 20);
}

#[test]
fn session_projection_requires_matching_commit_evidence() {
    let draft = object(json!({"role":"assistant","uuid":"wire-id","ts":7,"content":"first"}));
    assert!(!represented_in_history(&draft, &[]));
    let same = Arc::new(object(json!({"role":"assistant","uuid":"wire-id"})).into());
    assert!(represented_in_history(&draft, &[same]));
    let other = Arc::new(
        object(json!({"role":"assistant","uuid":"history-id","ts":6,"content":"first"})).into(),
    );
    assert!(!represented_in_history(&draft, &[other]));
    let collision = Arc::new(
        object(json!({"role":"assistant","uuid":"history-id","ts":7,"content":"different"})).into(),
    );
    assert!(!represented_in_history(&draft, &[collision]));
}
