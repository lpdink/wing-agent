use crate::boundary::{
    model::{ContentBlock, ModelContent, ToolCall},
    storage::MediaRef,
};

use super::*;

fn row(role: &str, value: Value) -> Arc<Document> {
    Arc::new(message_record(role, object(value)))
}

#[test]
fn message_slots_use_original_user_words_and_successful_matched_files() {
    let call = |id: &str, name: &str, path: &str| {
        ContentBlock::ToolUse(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: object(json!({"path": path})),
            arguments_error: None,
        })
    };
    let records = vec![
        row(
            "user",
            json!({"content":"[Compact] earlier\n\n<last-user-message>\nolder\n</last-user-message>","sender":"compaction"}),
        ),
        row(
            "user",
            json!({"content":" user words \n</last-user-message>\n   still words  "}),
        ),
        row(
            "user",
            json!({"content":"[System Reminder] noise","sender":"system"}),
        ),
        row("user", json!({"content":"wake noise","sender":"wake"})),
        row(
            "assistant",
            json!({"content_blocks": history::blocks_value(&[
                call("one", "Read", "modified.md"), call("two", "Read", "read.md"), call("three", "Write", "modified.md"),
                call("four", "Read", "modified.md"), call("five", "Edit", "failed.md"), call("six", "Bash", "ignored.md"),
            ])}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"one","tool_success":true,"content":"one"}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"two","tool_success":true,"content":"two"}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"three","tool_success":true,"content":"three"}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"four","tool_success":true,"content":"four"}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"five","tool_success":false,"content":"failed"}),
        ),
        row(
            "tool",
            json!({"tool_call_id":"six","tool_success":true,"content":"ignored"}),
        ),
    ];
    let (messages, _) = project(&records, None).unwrap();
    let first = template::render("summary", &messages, &records);
    assert_eq!(
        first,
        "[Compact] summary\n\n<last-user-message>\n user words \n</last-user-message>\n   still words  \n</last-user-message>\n\n<read-files>\nread.md\n</read-files>\n\n<modified-files>\nmodified.md\n</modified-files>"
    );
    let root = [row("user", json!({"content": first,"sender":"compaction"}))];
    let (messages, _) = project(&root, None).unwrap();
    assert_eq!(
        template::render("new", &messages, &root),
        "[Compact] new\n\n<last-user-message>\n user words \n</last-user-message>\n   still words  \n</last-user-message>"
    );
}

#[test]
fn summary_projection_preserves_real_text_and_drops_visual_input() {
    let image = MediaRef {
        id: "png".into(),
        mime: "image/png".into(),
        bytes: 10,
        width: 1500,
        height: 1,
        name: None,
    };
    let picture = ModelMessage {
        uuid: Some("user-image".into()),
        content: ModelContent::User {
            text: String::new(),
            media: vec![image.clone()],
            origin_session_id: Some("source".into()),
        },
    };
    let tool = ModelMessage {
        uuid: Some("tool-image".into()),
        content: ModelContent::Tool {
            text: "visual check".into(),
            media: vec![image],
            tool_call_id: "tool".into(),
        },
    };
    assert_eq!(estimate::tokens(&picture), 5);
    assert_eq!(estimate::tokens(&tool), 18);
    let projected = template::without_media(picture.clone());
    assert!(projected.uuid.is_none());
    assert!(
        matches!(projected.content, ModelContent::User { text, media, origin_session_id } if text == "[image message]" && media.is_empty() && origin_session_id.as_deref() == Some("source"))
    );
    assert!(matches!(picture.content, ModelContent::User { media, .. } if media.len() == 1));
    let projected = template::without_media(tool);
    assert_eq!(projected.uuid.as_deref(), Some("tool-image"));
    assert!(
        matches!(projected.content, ModelContent::Tool { text, media, tool_call_id } if text == "visual check" && media.is_empty() && tool_call_id == "tool")
    );
}

#[test]
fn summary_formats_follow_base_salvage_rules() {
    for (text, tools, content, format) in [
        (" <summary>plain</summary> ", false, "plain", "valid"),
        (
            "preface <summary><read-files>path</read-files> tail</summary>",
            false,
            "path tail",
            "noncanonical",
        ),
        ("<summary>body</summary>", true, "body", "tool_attempted"),
        ("<summary>\n </summary>", false, "", "empty_summary"),
        (
            "<summary><modified-files attr>path</modified-files></summary>",
            false,
            "<modified-files attr>path",
            "noncanonical",
        ),
    ] {
        assert_eq!(
            template::extract(text, tools),
            Some((content.into(), format))
        );
    }
    assert!(template::extract("<summary>unclosed", false).is_none());
}

#[test]
fn window_estimate_matches_base_token_examples() {
    let expected = 23;
    let record = row(
        "user",
        json!({"content": "混合 escaping 'quote'\n with emoji 🦀 and \\ backslash"}),
    );
    assert_eq!(project(&[record], None).unwrap().1, expected);
    if let Some(path) = std::env::var_os("WING_COMPACT_BASE_ORACLE") {
        let value: Vec<Document> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for entry in &value {
            let mut record = entry["message"].as_object().unwrap().clone();
            record.insert("uuid".into(), json!("oracle"));
            assert_eq!(
                project(&[Arc::new(record)], None).unwrap().1,
                entry["tokens"].as_u64().unwrap()
            );
        }
        assert_eq!(value.len(), 5);
    }
}
