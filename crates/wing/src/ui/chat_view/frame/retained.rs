//! Bounded rows between the selection anchor and the edge of the drawn viewport.

use std::collections::VecDeque;
use std::mem::size_of;

use crate::ui::selection::{Grapheme, RenderedRow, SelectionPoint, extract_text};

use super::FrameSnapshot;

pub(super) const PENDING_FRAME_BYTES: usize = 64 * 1024;
const MAX_ROWS: usize = 2048;
const MAX_ROW_BYTES: usize = 8 * 1024 * 1024 - PENDING_FRAME_BYTES;

pub(in crate::ui::chat_view) struct RetainedSelection {
    anchor: usize,
    start: usize,
    rows: VecDeque<RenderedRow>,
    payload_bytes: usize,
    row_limit: usize,
    byte_limit: usize,
    pub(super) stable_until: usize,
    pub(super) drawn_end: Option<usize>,
}

impl RetainedSelection {
    pub(super) fn new(anchor: usize) -> Self {
        Self {
            anchor,
            start: anchor,
            rows: VecDeque::new(),
            payload_bytes: 0,
            row_limit: MAX_ROWS,
            byte_limit: MAX_ROW_BYTES,
            stable_until: 0,
            drawn_end: None,
        }
    }

    pub(super) fn last_row(&self) -> Option<usize> {
        Some(self.start + self.rows.len().checked_sub(1)?)
    }

    pub(super) fn update(&mut self, mut previous: FrameSnapshot, current: &FrameSnapshot) {
        let viewport_start = current.scroll_offset;
        let viewport_end = viewport_start + current.rows.len();
        let before = self.anchor < viewport_start;
        let (start, end) = if before {
            (self.anchor, viewport_start)
        } else if self.anchor >= viewport_end {
            (viewport_end, self.anchor + 1)
        } else {
            self.rows = VecDeque::new();
            self.payload_bytes = 0;
            return;
        };
        while !self.rows.is_empty() && self.start < start {
            let row = self.rows.pop_front().unwrap();
            self.payload_bytes -= row_bytes(&row).unwrap();
            self.start += 1;
        }
        while self.last_row().is_some_and(|last| last >= end) {
            let row = self.rows.pop_back().unwrap();
            self.payload_bytes -= row_bytes(&row).unwrap();
        }
        if previous.width != current.width {
            return;
        }
        let mut row = if before {
            self.last_row().map_or(start, |last| last + 1)
        } else {
            let Some(prior) = self.rows.front().map_or(end, |_| self.start).checked_sub(1) else {
                return;
            };
            prior
        };
        while (start..end).contains(&row) && row < self.stable_until {
            let Some(rendered) = previous.take_row(row) else {
                break;
            };
            if !self.store(row, rendered, before) {
                break;
            }
            if !before && row == start {
                break;
            }
            row = if before { row + 1 } else { row - 1 };
        }
    }

    fn store(&mut self, vrow: usize, row: RenderedRow, at_back: bool) -> bool {
        let Some(payload) = row_bytes(&row).and_then(|bytes| self.payload_bytes.checked_add(bytes))
        else {
            return false;
        };
        if self.rows.len() == self.row_limit {
            return false;
        }
        let capacity = self.rows.capacity();
        let next_capacity = if capacity == self.rows.len() {
            capacity.saturating_mul(2).max(1).min(self.row_limit)
        } else {
            capacity
        };
        let Some(bytes) = next_capacity
            .checked_mul(size_of::<RenderedRow>())
            .and_then(|slots| slots.checked_add(payload))
        else {
            return false;
        };
        if bytes > self.byte_limit {
            return false;
        }
        if next_capacity > capacity {
            if self
                .rows
                .try_reserve_exact(next_capacity - self.rows.len())
                .is_err()
            {
                return false;
            }
            if self.rows.capacity() > next_capacity {
                self.rows = VecDeque::new();
                self.payload_bytes = 0;
                return false;
            }
        }
        self.payload_bytes = payload;
        if self.rows.is_empty() || !at_back {
            self.start = vrow;
        }
        if at_back {
            self.rows.push_back(row);
        } else {
            self.rows.push_front(row);
        }
        true
    }

    pub(super) fn text(
        self,
        visible: FrameSnapshot,
        bounds: (SelectionPoint, SelectionPoint),
    ) -> Result<Option<String>, ()> {
        let (first, last) = (bounds.0.row, bounds.1.row);
        let screen_start = visible.scroll_offset;
        let screen_end = screen_start + visible.rows.len();
        if first >= screen_start && last < screen_end {
            return Ok(visible.text(bounds));
        }
        let retained_end = self.start + self.rows.len();
        let rows = if retained_end == screen_start && first >= self.start && last < screen_end {
            self.rows
                .into_iter()
                .chain(visible.rows)
                .skip(first - self.start)
                .take(last - first + 1)
                .collect::<Vec<_>>()
        } else if screen_end == self.start && first >= screen_start && last < retained_end {
            visible
                .rows
                .into_iter()
                .chain(self.rows)
                .skip(first - screen_start)
                .take(last - first + 1)
                .collect()
        } else {
            return Err(());
        };
        Ok(extract_text(&rows, first, bounds, Some(visible.width)))
    }

    #[cfg(test)]
    pub(super) fn usage(&self) -> (usize, usize) {
        (
            self.rows.len(),
            self.payload_bytes + self.rows.capacity() * size_of::<RenderedRow>(),
        )
    }

    #[cfg(test)]
    pub(super) fn set_budget(&mut self, rows: usize, bytes: usize) {
        self.row_limit = rows;
        self.byte_limit = bytes;
    }
}

fn row_bytes(row: &RenderedRow) -> Option<usize> {
    row.graphemes.iter().try_fold(
        row.graphemes
            .capacity()
            .checked_mul(size_of::<Grapheme>())?,
        |bytes, grapheme| bytes.checked_add(grapheme.symbol.capacity()),
    )
}
