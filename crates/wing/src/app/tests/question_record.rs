use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthStr;

use super::support::{draw, key, sync_event, test_app, test_terminal};
use crate::app::session_sidebar::SessionSidebar;
use crate::app::{App, AppIntent};
use crate::protocol::{AskEndState, AskOption, AskQuestion, EventMeta, WingEvent};
use crate::shared::panels::ask::PanelFinish;
use crate::ui::chat_view::ChatCell;

const CHECK_PROMPT: &str = "What should we check?";
const MODE_PROMPT: &str = "Which mode?";

fn question(header: &str, prompt: &str, multi_select: bool, choices: &[&str]) -> AskQuestion {
    AskQuestion {
        id: header.to_lowercase(),
        header: header.into(),
        question: prompt.into(),
        multi_select,
        options: choices
            .iter()
            .map(|&label| AskOption {
                label: label.into(),
                description: String::new(),
            })
            .collect(),
    }
}

fn asks() -> Vec<AskQuestion> {
    vec![question(
        "Check",
        CHECK_PROMPT,
        true,
        &["API, UI", "API", "UI", "Docs"],
    )]
}

fn meta() -> EventMeta {
    EventMeta {
        created_at: "2026-01-01T00:00:00+00:00".into(),
        session_id: Some("test-session".into()),
        request_id: "question-record".into(),
    }
}

fn app_with_history(events: Vec<serde_json::Value>) -> App {
    let mut app = test_app();
    app.session_sidebar = SessionSidebar::new(false);
    app.handle_event(sync_event(vec![], None, vec![], events, None));
    app
}

fn sends(app: &mut App) -> Vec<(String, Option<String>, usize)> {
    app.drain_intents()
        .into_iter()
        .filter_map(|intent| match intent {
            AppIntent::SendMessage {
                content,
                tool_call_id,
                images,
                ..
            } => Some((content, tool_call_id, images.len())),
            _ => None,
        })
        .collect()
}

fn submit(
    id: &str,
    questions: &[AskQuestion],
    keys: impl IntoIterator<Item = KeyCode>,
    expected_reply: &str,
) -> App {
    let mut app = app_with_history(vec![]);
    app.handle_event(WingEvent::Ask {
        tool_call_id: id.into(),
        questions: questions.to_vec(),
        meta: meta(),
    });
    for code in keys {
        app.handle_key(key(code));
    }
    assert!(
        app.ask_panels
            .front()
            .expect("pending ask")
            .on_confirm_page()
    );
    assert!(sends(&mut app).is_empty(), "sent before submitting");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        sends(&mut app),
        [(expected_reply.into(), Some(id.into()), 0)]
    );
    app
}

fn settle_and_replay(app: &mut App, id: &str, questions: &[AskQuestion], answer: &str) -> App {
    let settled = WingEvent::AskSettled {
        tool_call_id: id.into(),
        questions: questions.to_vec(),
        state: AskEndState::Answered,
        answer: Some(answer.into()),
        meta: meta(),
    };
    let record = serde_json::to_value(&settled).expect("serialize settlement");
    app.handle_event(settled);
    app_with_history(vec![record])
}

fn record_rows(app: &mut App, id: &str, width: u16, settled: bool) -> Vec<String> {
    assert!(app.ask_panels.is_empty(), "record left an answerable panel");
    let cards: Vec<_> = app
        .chat
        .cells
        .iter()
        .filter_map(|cell| match cell.cell() {
            ChatCell::Ask(message) => Some(&message.panel),
            _ => None,
        })
        .collect();
    let [card] = cards.as_slice() else {
        panic!("expected one ask card, got {}", cards.len())
    };
    assert_eq!(card.tool_call_id, id);
    assert_eq!(card.finished, Some(PanelFinish::Submitted));
    assert_eq!(card.settled, settled.then_some(AskEndState::Answered));

    let mut terminal = test_terminal(width, 32);
    draw(app, &mut terminal);
    let area = app.chat.geometry().area;
    let buffer = terminal.backend().buffer();
    let rows: Vec<_> = (area.y..area.bottom())
        .map(|y| {
            let mut row = String::new();
            let mut x = area.x;
            while x < area.right() {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            row.trim().to_owned()
        })
        .collect();
    assert!(
        sends(app).is_empty(),
        "settlement, replay or redraw sent another reply"
    );
    let start = rows
        .iter()
        .position(|row| row.starts_with("? Check"))
        .unwrap_or_else(|| panic!("completed question tab missing: {rows:?}"));
    rows[start..].to_vec()
}

fn assert_short_record(rows: &[String], expected: &[(&str, &str)]) {
    let mut next = 0;
    let mut arrows = 0;
    for (prompt, answer) in expected {
        assert_eq!(
            rows.iter().filter(|row| *row == prompt).count(),
            1,
            "{rows:?}"
        );
        let offset = rows[next..]
            .iter()
            .position(|row| row == prompt)
            .unwrap_or_else(|| panic!("prompt {prompt:?} out of order: {rows:?}"));
        next += offset + 1;
        for line in answer.split('\n') {
            assert_eq!(rows.get(next), Some(&format!("→ {line}")), "{rows:?}");
            next += 1;
            arrows += 1;
        }
    }
    assert_eq!(
        rows.iter().filter(|row| row.starts_with("→ ")).count(),
        arrows,
        "{rows:?}"
    );
}

fn check_short_path(
    id: &str,
    questions: &[AskQuestion],
    keys: impl IntoIterator<Item = KeyCode>,
    reply: &str,
    local_answers: &[(&str, &str)],
    authority: Option<(&str, &[(&str, &str)])>,
) {
    let mut live = submit(id, questions, keys, reply);
    let local = [80, 40].map(|width| record_rows(&mut live, id, width, false));
    let (answer, expected) = authority.unwrap_or((reply, local_answers));
    let mut replay = settle_and_replay(&mut live, id, questions, answer);
    for (index, width) in [80, 40].into_iter().enumerate() {
        let settled = record_rows(&mut live, id, width, true);
        let replayed = record_rows(&mut replay, id, width, true);
        assert_short_record(&local[index], local_answers);
        assert_short_record(&settled, expected);
        assert_short_record(&replayed, expected);
        assert_eq!(settled, replayed, "settlement and replay at width {width}");
    }
}

#[test]
fn comma_in_one_choice_survives_submission_and_replay() {
    use KeyCode::{Char, Enter};
    check_short_path(
        "comma-label",
        &asks(),
        [Char(' '), Enter],
        "Check: API, UI",
        &[(CHECK_PROMPT, "API, UI")],
        None,
    );
}

#[test]
fn two_choices_share_one_answer_arrow() {
    use KeyCode::{Char, Down, Enter};
    check_short_path(
        "two-choices",
        &asks(),
        [Down, Char(' '), Down, Char(' '), Enter],
        "Check: API, UI",
        &[(CHECK_PROMPT, "API, UI")],
        None,
    );
}

#[test]
fn free_text_survives_until_replaced_by_the_authoritative_answer() {
    use KeyCode::{Down, Enter};
    let keys = [Down; 4]
        .into_iter()
        .chain("API, UI".chars().map(KeyCode::Char))
        .chain([Enter]);
    check_short_path(
        "free-text",
        &asks(),
        keys,
        "Check: API, UI",
        &[(CHECK_PROMPT, "API, UI")],
        Some(("Check: 新值, 已确认", &[(CHECK_PROMPT, "新值, 已确认")])),
    );
}

fn check_docs(id: &str, custom: &str, answer: &str) {
    use KeyCode::{Char, Down, Enter};
    let keys = [Down, Down, Down, Char(' '), Down]
        .into_iter()
        .chain(custom.chars().map(Char))
        .chain([Enter]);
    check_short_path(
        id,
        &asks(),
        keys,
        &format!("Check: {answer}"),
        &[(CHECK_PROMPT, answer)],
        None,
    );
}

#[test]
fn docs_answer_preserves_the_space_between_adjacent_commas() {
    check_docs("docs-with-gap", "x, , y", "Docs, x, , y");
}

#[test]
fn docs_answer_without_the_gap_is_distinct() {
    check_docs("docs-without-gap", "x, y", "Docs, x, y");
}

#[test]
fn answers_follow_question_order() {
    use KeyCode::{Char, Down, Enter};
    let mut questions = asks();
    questions.push(question("Mode", MODE_PROMPT, false, &["Slow", "Fast"]));
    check_short_path(
        "two-questions",
        &questions,
        [Down, Char(' '), Down, Char(' '), Enter, Down, Enter],
        "Check: API, UI\nMode: Fast",
        &[(CHECK_PROMPT, "API, UI"), (MODE_PROMPT, "Fast")],
        None,
    );
}

#[test]
fn hard_line_breaks_in_a_choice_each_get_an_answer_arrow() {
    use KeyCode::{Char, Enter};
    let answer = "API, UI\nDocs, guides";
    let questions = [question("Check", CHECK_PROMPT, true, &[answer])];
    check_short_path(
        "hard-break",
        &questions,
        [Char(' '), Enter],
        &format!("Check: {answer}"),
        &[(CHECK_PROMPT, answer)],
        None,
    );
}

#[test]
fn long_answer_wraps_and_resizes_with_one_arrow() {
    use KeyCode::{Down, Enter};
    let answer = "start-marker alpha, beta, gamma, delta, epsilon, zeta, end-marker";
    let reply = format!("Check: {answer}");
    let questions = asks();
    let id = "long-answer";
    let keys = [Down; 4]
        .into_iter()
        .chain(answer.chars().map(KeyCode::Char))
        .chain([Enter]);
    let mut live = submit(id, &questions, keys, &reply);
    assert_wraps(&mut live, id, answer, false);
    let mut replay = settle_and_replay(&mut live, id, &questions, &reply);
    assert_wraps(&mut live, id, answer, true);
    assert_wraps(&mut replay, id, answer, true);
}

fn assert_wraps(app: &mut App, id: &str, answer: &str, settled: bool) {
    let wide = record_rows(app, id, 80, settled);
    assert_short_record(&wide, &[(CHECK_PROMPT, answer)]);
    let narrow = record_rows(app, id, 40, settled);
    let prompt = narrow
        .iter()
        .position(|row| row == CHECK_PROMPT)
        .expect("wrapped prompt");
    let answer_rows: Vec<_> = narrow[prompt + 1..]
        .iter()
        .take_while(|row| !row.is_empty())
        .cloned()
        .collect();
    assert!(answer_rows.len() > 1, "answer did not wrap: {narrow:?}");
    assert_eq!(answer_rows.join(" "), format!("→ {answer}"), "{narrow:?}");
    assert_eq!(
        narrow.iter().filter(|row| row.starts_with("→ ")).count(),
        1,
        "{narrow:?}"
    );
    assert_eq!(record_rows(app, id, 80, settled), wide);
}
