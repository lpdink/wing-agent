//! Cumulative heights of the committed transcript, in display order.

use crate::render::markdown::ImageOpts;
use crate::render::renderable::CellContext;
use crate::ui::cached_cell::CachedCell;

/// The ends keep their last-frame positions until refresh. Content edits dirty individual cells;
/// insertions and removals invalidate every position from the edit onward. Tail appends enter the
/// unmeasured suffix automatically.
#[derive(Default)]
pub(super) struct CellHeights {
    ends: Vec<usize>,
    dirty: Vec<usize>,
    timers: Vec<usize>,
    rebuild_from: Option<usize>,
    context: Option<(u16, bool, ImageOpts)>,
}

impl CellHeights {
    pub(super) fn invalidate(&mut self, index: usize) {
        self.dirty.push(index);
    }

    pub(super) fn dirty_count(&self) -> usize {
        self.dirty.len()
    }

    pub(super) fn mark_timer_ticks(&mut self, from: usize) {
        self.timers.extend(self.dirty.drain(from..));
    }

    pub(super) fn first_timer_layout_change(
        &self,
        cells: &mut [CachedCell],
        width: u16,
        ctx: &CellContext<'_>,
        before: usize,
    ) -> Option<usize> {
        self.timers
            .iter()
            .copied()
            .filter(|&index| index < before)
            .filter(|&index| {
                let (Some(cell), Some(&end)) = (cells.get_mut(index), self.ends.get(index)) else {
                    return true;
                };
                cell.compute_height(width, ctx) != end - self.start(index)
            })
            .min()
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
        if !self.matches_context(width, expanded, ctx.images) {
            // Image metadata and workspace changes can move rows or reveal candidates even in
            // offscreen cells. Reproject them before the app submits the next batch of probes.
            self.context = Some((width, expanded, ctx.images.clone()));
            self.structure_changed(0);
        }
        let old_len = self.ends.len();
        debug_assert!(cells.len() >= old_len || self.rebuild_from.is_some());
        let rebuild_from = self.rebuild_from.take().unwrap_or(old_len).min(old_len);
        self.ends.truncate(rebuild_from.min(cells.len()));
        // Mutations to indices at and after a structural edit are covered by rebuilding the suffix.
        // The prefix is still indexed by the same cell positions.
        self.dirty.append(&mut self.timers);
        self.dirty.sort_unstable();
        self.dirty.dedup();
        {
            let retained_len = self.ends.len();
            let mut dirty = self
                .dirty
                .drain(..)
                .take_while(|&index| index < retained_len);
            let changed = dirty.find_map(|index| {
                let start = index.checked_sub(1).map_or(0, |prior| self.ends[prior]);
                let end = start + measure(&mut cells[index]);
                (end != self.ends[index]).then_some((index, end))
            });
            if let Some((index, end)) = changed {
                // Walk the suffix once after the first height change. Additional dirty cells may
                // change that suffix again, so apply their new heights as we pass them.
                let mut old_end = std::mem::replace(&mut self.ends[index], end);
                let mut new_end = end;
                let mut dirty = dirty.peekable();
                for (index, end) in self.ends.iter_mut().enumerate().skip(index + 1) {
                    let height = if dirty.next_if_eq(&index).is_some() {
                        measure(&mut cells[index])
                    } else {
                        *end - old_end
                    };
                    old_end = *end;
                    new_end += height;
                    *end = new_end;
                }
            }
        }
        let mut end = self.total();
        for cell in &mut cells[self.ends.len()..] {
            end += measure(cell);
            self.ends.push(end);
        }
        debug_assert_eq!(self.ends.len(), cells.len());
        debug_assert!(self.ends.is_sorted());
    }

    pub(super) fn matches_context(&self, width: u16, expanded: bool, images: &ImageOpts) -> bool {
        self.context
            .as_ref()
            .is_some_and(|(w, e, i)| *w == width && *e == expanded && i == images)
    }

    pub(super) fn first_unstable_cell(&self, cell_count: usize) -> Option<usize> {
        let unmeasured = (cell_count != self.ends.len()).then_some(cell_count.min(self.ends.len()));
        self.dirty
            .iter()
            .copied()
            .chain(self.rebuild_from)
            .chain(unmeasured)
            .min()
    }

    pub(super) fn only_dirty_cell(&self, index: usize, cell_count: usize) -> bool {
        self.rebuild_from.is_none()
            && cell_count == self.ends.len()
            && self.dirty.iter().all(|&dirty| dirty == index)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::markdown::CellPixels;
    use crate::ui::chat_view::ChatCell;

    fn cell(text: &str) -> CachedCell {
        CachedCell::new(ChatCell::SystemMessage(text.into()))
    }

    #[test]
    fn invalidation_preserves_the_prefix_and_rebuilds_changed_positions() {
        let (palette, layout) = super::super::test_support::test_ctx();
        let mut ctx = super::super::test_support::make_ctx(&palette, &layout);
        let mut cells = vec![cell("one"), cell("four"), cell("seven")];
        let mut heights = CellHeights::default();
        let refresh = |heights: &mut CellHeights,
                       cells: &mut [CachedCell],
                       width,
                       ctx: &CellContext<'_>,
                       want| {
            let mut visited = 0;
            heights.refresh(cells, width, ctx, |cell| {
                visited += 1;
                let ChatCell::SystemMessage(text) = cell.cell() else {
                    unreachable!();
                };
                text.len()
            });
            assert_eq!(visited, want);
        };

        refresh(&mut heights, &mut cells, 80, &ctx, 3);
        refresh(&mut heights, &mut cells, 80, &ctx, 0);
        assert_eq!(heights.total(), 12);
        assert_eq!(heights.first_visible(2), 0);
        assert_eq!(heights.first_visible(3), 1);

        cells[0] = cell("to");
        heights.invalidate(0);
        cells.insert(2, cell("a"));
        heights.structure_changed(2);
        refresh(&mut heights, &mut cells, 80, &ctx, 3);
        assert_eq!(heights.ends, [2, 6, 7, 12]);
        assert_eq!(heights.first_visible(6), 2);
        assert_eq!(heights.first_visible(12), 4);

        cells.remove(1);
        heights.structure_changed(1);
        refresh(&mut heights, &mut cells, 80, &ctx, 2);
        assert_eq!(heights.ends, [2, 3, 8]);
        refresh(&mut heights, &mut cells, 40, &ctx, 3);
        ctx.thinking_expanded = Some(false);
        refresh(&mut heights, &mut cells, 40, &ctx, 3);
        let images = ImageOpts::anchor(None, Vec::new(), CellPixels::new(10, 20));
        ctx.images = &images;
        refresh(&mut heights, &mut cells, 40, &ctx, 3);
        refresh(&mut heights, &mut cells, 40, &ctx, 0);
    }
}
