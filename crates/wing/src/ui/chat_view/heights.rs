//! Cumulative heights of the committed transcript, in display order.

use crate::render::markdown::ImageOpts;
use crate::render::renderable::CellContext;
use crate::ui::cached_cell::CachedCell;

#[derive(Default)]
pub(super) struct CellHeights {
    ends: Vec<usize>,
    dirty: Vec<usize>,
    rebuild_from: Option<usize>,
    context: Option<(u16, bool, ImageOpts)>,
}

impl CellHeights {
    pub(super) fn invalidate(&mut self, index: usize) {
        self.dirty.push(index);
    }

    pub(super) fn structure_changed(&mut self, index: usize) {
        self.rebuild_from = Some(self.rebuild_from.map_or(index, |prior| prior.min(index)));
    }

    pub(super) fn refresh(
        &mut self,
        cells: &mut [CachedCell],
        width: u16,
        ctx: &CellContext<'_>,
        mut measure: impl FnMut(&mut CachedCell) -> usize,
    ) {
        let expanded = ctx.thinking_mode.expanded(ctx.thinking_expanded);
        if self
            .context
            .as_ref()
            .is_none_or(|(w, e, images)| *w != width || *e != expanded || images != ctx.images)
        {
            self.context = Some((width, expanded, ctx.images.clone()));
            self.structure_changed(0);
        }
        let old_len = self.ends.len();
        let rebuild_from = self.rebuild_from.take().unwrap_or(old_len).min(old_len);
        self.ends.truncate(rebuild_from.min(cells.len()));
        // Mutations to indices at and after a structural edit are covered by rebuilding the suffix.
        // The prefix is still indexed by the same cell positions.
        self.dirty.sort_unstable();
        self.dirty.dedup();
        for index in self.dirty.drain(..) {
            if index >= self.ends.len() {
                break;
            }
            let start = index.checked_sub(1).map_or(0, |prior| self.ends[prior]);
            let previous_end = self.ends[index];
            let end = start + measure(&mut cells[index]);
            if end != previous_end {
                for row in &mut self.ends[index..] {
                    *row = *row - previous_end + end;
                }
            }
        }
        let mut end = self.total();
        for cell in &mut cells[self.ends.len()..] {
            end += measure(cell);
            self.ends.push(end);
        }
    }

    pub(super) fn len(&self) -> usize {
        self.ends.len()
    }

    pub(super) fn total(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    pub(super) fn start(&self, index: usize) -> usize {
        index.checked_sub(1).map_or(0, |prior| self.ends[prior])
    }

    pub(super) fn end(&self, index: usize) -> usize {
        self.ends[index]
    }

    pub(super) fn first_visible(&self, row: usize) -> usize {
        self.ends.partition_point(|&end| end <= row)
    }
}
