use super::*;

#[test]
fn missing_owner_has_no_dream_snapshot() {
    let result = snapshot(&Weak::new(), 1);
    assert!(matches!(result, Err(err) if err.kind == ErrorKind::HistoryChanged));
}
