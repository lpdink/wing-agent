//! Connection-local snapshots for ACP `session/list` pagination.

use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::Error;
use agent_client_protocol::schema::v1::{ErrorCode, ListSessionsResponse, SessionInfo};
use uuid::Uuid;

pub(super) const PAGE_SIZE: usize = 100;
const MAX_ROUNDS: usize = 4;
const BYTE_BUDGET: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct SessionLists(Mutex<RetainedLists>);

impl SessionLists {
    pub(super) fn start(
        &self,
        cwd: Option<&Path>,
        mut entries: impl Iterator<Item = SessionInfo>,
    ) -> Result<ListSessionsResponse, Error> {
        let first = entries.by_ref().take(PAGE_SIZE).collect();
        let mut remaining = entries.peekable();
        if remaining.peek().is_none() {
            return Ok(ListSessionsResponse::new(first));
        }

        let round = Round::new(cwd.map(Path::to_path_buf), remaining.collect())?;
        let cursor = format_cursor(round.id, 1);
        // Drop evicted snapshots after unlocking the index.
        let mut evicted = Vec::new();
        self.0
            .lock()
            .expect("session list state")
            .insert(round, &mut evicted)?;
        Ok(ListSessionsResponse::new(first).next_cursor(cursor))
    }

    pub(super) fn next(
        &self,
        raw_cursor: &str,
        cwd: Option<&Path>,
    ) -> Result<ListSessionsResponse, Error> {
        let (id, page) = parse_cursor(raw_cursor).ok_or_else(|| {
            tracing::debug!("acp: malformed session list cursor");
            invalid_cursor()
        })?;
        let page = self
            .0
            .lock()
            .expect("session list state")
            .page(id, page, cwd);
        let page = page.ok_or_else(|| {
            tracing::debug!("acp: session list cursor does not match a retained page or cwd");
            invalid_cursor()
        })?;
        let entries = page.tail[page.range].to_vec();
        Ok(ListSessionsResponse::new(entries).next_cursor(page.next_cursor))
    }
}

struct RetainedLists {
    rounds: Vec<Round>,
    projection_bytes: usize,
    budget: usize,
}

impl Default for RetainedLists {
    fn default() -> Self {
        Self {
            rounds: Vec::with_capacity(MAX_ROUNDS),
            projection_bytes: 0,
            budget: BYTE_BUDGET,
        }
    }
}

impl RetainedLists {
    fn index_bytes(&self) -> usize {
        self.rounds.capacity() * size_of::<Round>()
    }

    fn insert(&mut self, round: Round, evicted: &mut Vec<Round>) -> Result<(), Error> {
        let available_for_other_rounds = self
            .budget
            .checked_sub(self.index_bytes())
            .and_then(|budget| budget.checked_sub(round.bytes))
            .ok_or_else(too_large)?;
        while self.rounds.len() == MAX_ROUNDS || self.projection_bytes > available_for_other_rounds
        {
            let oldest = self.rounds.remove(0);
            self.projection_bytes -= oldest.bytes;
            evicted.push(oldest);
        }
        self.projection_bytes += round.bytes;
        self.rounds.push(round);
        Ok(())
    }

    fn page(&mut self, id: Uuid, number: usize, cwd: Option<&Path>) -> Option<Page> {
        let index = self.rounds.iter().position(|round| round.id == id)?;
        let round = &mut self.rounds[index];
        if number > round.issued_through || cwd.is_some_and(|cwd| round.cwd.as_deref() != Some(cwd))
        {
            return None;
        }
        let start = number.checked_sub(1)?.checked_mul(PAGE_SIZE)?;
        let end = start.checked_add(PAGE_SIZE)?.min(round.tail.len());
        if start >= end {
            return None;
        }
        let next_cursor = if end < round.tail.len() {
            let next = number.checked_add(1)?;
            round.issued_through = round.issued_through.max(next);
            Some(format_cursor(id, next))
        } else {
            None
        };
        let page = Page {
            tail: Arc::clone(&round.tail),
            range: start..end,
            next_cursor,
        };
        self.rounds[index..].rotate_left(1);
        Some(page)
    }
}

struct Round {
    id: Uuid,
    cwd: Option<PathBuf>,
    tail: Arc<Vec<SessionInfo>>,
    issued_through: usize,
    bytes: usize,
}

impl Round {
    fn new(cwd: Option<PathBuf>, tail: Vec<SessionInfo>) -> Result<Self, Error> {
        let bytes = retained_bytes(
            &tail,
            tail.capacity(),
            cwd.as_ref().map_or(0, PathBuf::capacity),
        )
        .ok_or_else(too_large)?;
        Ok(Self {
            id: Uuid::new_v4(),
            cwd,
            tail: Arc::new(tail),
            issued_through: 1,
            bytes,
        })
    }
}

struct Page {
    tail: Arc<Vec<SessionInfo>>,
    range: std::ops::Range<usize>,
    next_cursor: Option<String>,
}

fn retained_bytes(entries: &[SessionInfo], capacity: usize, cwd_capacity: usize) -> Option<usize> {
    let arc_counts = size_of::<[usize; 2]>();
    let slots = size_of::<SessionInfo>().checked_mul(capacity)?;
    let fixed = size_of::<Vec<SessionInfo>>() + arc_counts;
    // session_entry only allocates an ID, a cwd, and optional title and timestamp.
    let base = fixed.checked_add(slots)?.checked_add(cwd_capacity)?;
    entries.iter().try_fold(base, |total, entry| {
        total
            .checked_add(arc_counts)?
            .checked_add(entry.session_id.0.len())?
            .checked_add(entry.cwd.capacity())?
            .checked_add(entry.title.as_ref().map_or(0, String::capacity))?
            .checked_add(entry.updated_at.as_ref().map_or(0, String::capacity))
    })
}

fn format_cursor(id: Uuid, page: usize) -> String {
    format!("{}:{page}", id.simple())
}

fn parse_cursor(raw: &str) -> Option<(Uuid, usize)> {
    let (id_text, page) = raw.split_once(':')?;
    let id = Uuid::try_parse(id_text).ok()?;
    if id.simple().encode_lower(&mut Uuid::encode_buffer()) != id_text
        || !matches!(page.as_bytes().first(), Some(b'1'..=b'9'))
    {
        return None;
    }
    Some((id, page.parse().ok()?))
}

fn invalid_cursor() -> Error {
    Error::new(
        ErrorCode::InvalidParams.into(),
        "Invalid or expired session list cursor. Omit cursor to list sessions again.",
    )
}

fn too_large() -> Error {
    tracing::debug!("acp: session list snapshot exceeds retention budget");
    Error::new(
        ErrorCode::InternalError.into(),
        "Session list is too large to paginate. List sessions again with a narrower cwd.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(count: usize) -> impl Iterator<Item = SessionInfo> {
        (0..count).map(|i| SessionInfo::new(format!("s{i:04}"), "/synthetic/a"))
    }

    fn refresh(lists: &SessionLists) -> String {
        lists
            .start(None, entries(PAGE_SIZE + 1))
            .unwrap()
            .next_cursor
            .unwrap()
    }

    fn assert_invalid(result: Result<ListSessionsResponse, Error>) {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert!(error.message.contains("Omit cursor"));
    }

    #[test]
    fn issues_only_reachable_pages_and_replays_any_issued_page() {
        let lists = SessionLists::default();
        for count in [0, PAGE_SIZE - 1, PAGE_SIZE] {
            let only = lists.start(None, entries(count)).unwrap();
            assert_eq!(only.sessions.len(), count);
            assert!(only.next_cursor.is_none());
        }
        assert!(lists.0.lock().unwrap().rounds.is_empty());

        let first = lists.start(None, entries(2 * PAGE_SIZE + 1)).unwrap();
        assert_eq!(first.sessions, entries(PAGE_SIZE).collect::<Vec<_>>());
        let cursor = first.next_cursor.unwrap();
        let (round, _) = parse_cursor(&cursor).unwrap();
        let unissued = format_cursor(round, 2);
        assert_invalid(lists.next(&unissued, None));
        let second = lists.next(&cursor, None).unwrap();
        assert_eq!(
            second.sessions,
            entries(2 * PAGE_SIZE).skip(PAGE_SIZE).collect::<Vec<_>>()
        );
        assert_eq!(second.next_cursor.as_deref(), Some(unissued.as_str()));
        let last = lists.next(&unissued, None).unwrap();
        assert_eq!(
            last.sessions,
            entries(2 * PAGE_SIZE + 1)
                .skip(2 * PAGE_SIZE)
                .collect::<Vec<_>>()
        );
        assert!(last.next_cursor.is_none());
        assert_eq!(lists.next(&cursor, None).unwrap(), second);
        assert_eq!(lists.next(&unissued, None).unwrap(), last);
        assert_invalid(lists.next(&format_cursor(round, 3), None));
        assert_invalid(lists.next(&format_cursor(round, usize::MAX), None));
    }

    #[test]
    fn rejects_noncanonical_foreign_and_mismatched_cursors() {
        let lists = SessionLists::default();
        let cwd = Path::new("/synthetic/a");
        let cursor = lists
            .start(Some(cwd), entries(PAGE_SIZE + 1))
            .unwrap()
            .next_cursor
            .unwrap();
        let (id, _) = parse_cursor(&cursor).unwrap();
        let malformed = [
            String::new(),
            "100".to_owned(),
            "not-a-cursor".to_owned(),
            format!("{id}:1"),
            format!("{}:01", id.simple()),
            format!("{}:+1", id.simple()),
            format!("{}:0", id.simple()),
            format!("{}:1:1", id.simple()),
            format!("{}:{}0", id.simple(), usize::MAX),
            format_cursor(Uuid::new_v4(), 1),
        ];
        for raw in &malformed {
            assert_invalid(lists.next(raw, None));
        }
        let page = lists.next(&cursor, None).unwrap();
        assert_eq!(lists.next(&cursor, Some(cwd)).unwrap(), page);
        assert_eq!(
            lists
                .next(&cursor, Some(Path::new("/synthetic//a/")))
                .unwrap(),
            page
        );
        assert_invalid(lists.next(&cursor, Some(Path::new("/synthetic/a/sub"))));
        assert_invalid(lists.next(&refresh(&lists), Some(cwd)));
        assert_invalid(SessionLists::default().next(&cursor, None));
    }

    #[test]
    fn keeps_four_recent_rounds_and_releases_them_when_dropped() {
        let lists = SessionLists::default();
        let cursors: Vec<_> = (0..MAX_ROUNDS).map(|_| refresh(&lists)).collect();
        lists.next(&cursors[0], None).unwrap();
        assert_invalid(lists.next(&cursors[1], Some(Path::new("/synthetic/a"))));
        refresh(&lists);
        assert_invalid(lists.next(&cursors[1], None));
        for index in [0, 2, 3] {
            lists.next(&cursors[index], None).unwrap();
        }
        for _ in 0..100 {
            refresh(&lists);
            let state = lists.0.lock().unwrap();
            assert_eq!(state.rounds.len(), MAX_ROUNDS);
            assert_eq!(
                state.projection_bytes,
                state.rounds.iter().map(|round| round.bytes).sum::<usize>()
            );
            assert!(state.index_bytes() + state.projection_bytes <= BYTE_BUDGET);
        }
        let tail = Arc::downgrade(&lists.0.lock().unwrap().rounds[0].tail);
        drop(lists);
        assert!(tail.upgrade().is_none());
    }

    #[test]
    fn admits_the_budget_boundary_and_preserves_rounds_on_oversize() {
        let example = Round::new(
            None,
            vec![SessionInfo::new("tail", "/synthetic/a").title("x")],
        )
        .unwrap();
        let budget = example.bytes + RetainedLists::default().index_bytes();
        let lists = SessionLists(Mutex::new(RetainedLists {
            budget,
            ..RetainedLists::default()
        }));
        let first_entries =
            || entries(PAGE_SIZE).chain([SessionInfo::new("tail", "/synthetic/a").title("x")]);
        let cursor = lists
            .start(None, first_entries())
            .unwrap()
            .next_cursor
            .unwrap();
        {
            let state = lists.0.lock().unwrap();
            assert_eq!(state.index_bytes() + state.projection_bytes, budget);
        }

        let oversize =
            entries(PAGE_SIZE).chain([SessionInfo::new("tail", "/synthetic/a").title("xx")]);
        let error = lists.start(None, oversize).unwrap_err();
        assert_eq!(error.code, ErrorCode::InternalError);
        assert!(error.message.contains("narrower cwd"));
        assert!(lists.next(&cursor, None).is_ok());
        {
            let state = lists.0.lock().unwrap();
            assert_eq!(state.index_bytes() + state.projection_bytes, budget);
        }

        let replacement = lists
            .start(None, first_entries())
            .unwrap()
            .next_cursor
            .unwrap();
        assert_invalid(lists.next(&cursor, None));
        assert!(lists.next(&replacement, None).is_ok());
        {
            let state = lists.0.lock().unwrap();
            assert_eq!(state.index_bytes() + state.projection_bytes, budget);
        }
    }

    #[test]
    fn counts_all_allocated_index_slots_before_evicting_rounds() {
        let budget = 4096;
        let lists = SessionLists(Mutex::new(RetainedLists {
            budget,
            ..RetainedLists::default()
        }));
        let cursors: Vec<_> = (0..MAX_ROUNDS).map(|_| refresh(&lists)).collect();
        let index = lists.0.lock().unwrap().rounds.capacity() * size_of::<Round>();
        let entry = SessionInfo::new("tail", "/synthetic/a");
        let tail_without_title = size_of::<Vec<SessionInfo>>()
            + 2 * size_of::<[usize; 2]>()
            + size_of::<SessionInfo>()
            + entry.session_id.0.len()
            + entry.cwd.capacity();
        let fits = budget - index - tail_without_title;
        let start = |title_len| {
            let tail = entry.clone().title("x".repeat(title_len));
            lists.start(None, entries(PAGE_SIZE).chain([tail]))
        };
        let error = start(fits + 1).expect_err("the allocated index makes this round too large");
        assert_eq!(error.code, ErrorCode::InternalError);
        for cursor in &cursors {
            lists.next(cursor, None).unwrap();
        }
        let replacement = start(fits).unwrap().next_cursor.unwrap();
        for cursor in &cursors {
            assert_invalid(lists.next(cursor, None));
        }
        assert_eq!(
            lists.next(&replacement, None).unwrap().sessions[0]
                .title
                .as_ref()
                .unwrap()
                .len(),
            fits
        );
    }

    #[test]
    fn exhausts_default_byte_budget_before_the_round_limit() {
        let lists = SessionLists::default();
        let start = || {
            let tail = SessionInfo::new("tail", "/synthetic/a").title("x".repeat(10 * 1024 * 1024));
            lists
                .start(None, entries(PAGE_SIZE).chain([tail]))
                .unwrap()
                .next_cursor
                .unwrap()
        };
        let a = start();
        let b = start();
        let c = start();
        lists.next(&a, None).unwrap();
        let d = start();
        assert_invalid(lists.next(&b, None));
        for cursor in [&a, &c, &d] {
            assert!(lists.next(cursor, None).is_ok());
        }
        let state = lists.0.lock().unwrap();
        assert_eq!(state.rounds.len(), 3);
        assert!(
            (30 * 1024 * 1024..=BYTE_BUDGET)
                .contains(&(state.index_bytes() + state.projection_bytes))
        );
    }

    #[test]
    #[allow(clippy::print_stderr)]
    fn representative_lists_fit_the_default_budget() {
        for (count, title) in [
            (4096, "item0000".to_owned()),
            (10_000, "item0000".to_owned()),
            (10_000, "会".repeat(128)),
        ] {
            let lists = SessionLists::default();
            let dated = entries(count).map(|entry| {
                entry
                    .title(title.clone())
                    .updated_at("2026-01-02T03:04:05+00:00")
            });
            assert!(lists.start(None, dated).unwrap().next_cursor.is_some());
            let state = lists.0.lock().unwrap();
            assert_eq!(state.rounds[0].tail.len(), count - PAGE_SIZE);
            assert!(state.index_bytes() + state.projection_bytes <= BYTE_BUDGET);
            eprintln!(
                "{count} rows, {} title bytes: {} retained bytes",
                title.len(),
                state.index_bytes() + state.projection_bytes
            );
        }
    }

    #[test]
    fn accounting_overflow_fails_closed() {
        assert!(retained_bytes(&[], usize::MAX, 0).is_none());
        assert!(retained_bytes(&[], 1, usize::MAX).is_none());
    }
}
