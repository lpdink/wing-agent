use std::{
    fmt::{self, Write},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Clone, Copy)]
pub(super) enum BatchOutcome {
    Timeout,
    Cancelled,
    GenerationError,
    Invalid,
    Empty,
    Unconfirmed,
    Partial,
    WriteError,
    Saved,
}

#[derive(Clone, Copy)]
pub(super) enum AsideOutcome {
    Success,
    Error,
    Cancelled,
}

#[derive(Clone, Copy)]
pub(super) enum NoteOutcome {
    Inserted,
    Failed,
    Unconfirmed,
    Skipped,
}

const BATCHES: [&str; 9] = [
    "timeout",
    "cancelled",
    "generation_error",
    "invalid",
    "empty",
    "unconfirmed",
    "partial",
    "write_error",
    "saved",
];
const ASIDE: [&str; 3] = ["success", "error", "cancelled"];
const NOTES: [&str; 4] = ["inserted", "failed", "unconfirmed", "skipped"];

#[derive(Default)]
pub(super) struct Counters {
    pub started: AtomicU64,
    pub aside_started: AtomicU64,
    pub finished: [AtomicU64; BATCHES.len()],
    pub aside_finished: [AtomicU64; ASIDE.len()],
    pub notes: [AtomicU64; NOTES.len()],
}

#[derive(Clone, Debug)]
pub struct DreamMetrics {
    started: u64,
    finished: [u64; BATCHES.len()],
    notes: [u64; NOTES.len()],
    aside_started: u64,
    aside_finished: [u64; ASIDE.len()],
}

impl Counters {
    pub(super) fn snapshot(&self) -> DreamMetrics {
        DreamMetrics {
            started: self.started.load(Relaxed),
            finished: self.finished.each_ref().map(|count| count.load(Relaxed)),
            notes: self.notes.each_ref().map(|count| count.load(Relaxed)),
            aside_started: self.aside_started.load(Relaxed),
            aside_finished: self
                .aside_finished
                .each_ref()
                .map(|count| count.load(Relaxed)),
        }
    }
}

impl DreamMetrics {
    /// Writes the three Dream-specific metric families, including zero-valued series.
    pub fn write_prometheus(&self, output: &mut impl Write) -> fmt::Result {
        writeln!(
            output,
            "# HELP wing_dream_started_total Dream batches admitted"
        )?;
        writeln!(output, "# TYPE wing_dream_started_total counter")?;
        writeln!(output, "wing_dream_started_total {}", self.started)?;
        writeln!(
            output,
            "# HELP wing_dream_finished_total Dream batch outcomes (timeout means the Dream generation deadline expired)"
        )?;
        writeln!(output, "# TYPE wing_dream_finished_total counter")?;
        for (outcome, count) in BATCHES.iter().zip(self.finished) {
            writeln!(
                output,
                "wing_dream_finished_total{{outcome=\"{outcome}\"}} {count}"
            )?;
        }
        writeln!(
            output,
            "# HELP wing_dream_notes_total Dream candidate note outcomes"
        )?;
        writeln!(output, "# TYPE wing_dream_notes_total counter")?;
        for (outcome, count) in NOTES.iter().zip(self.notes) {
            writeln!(
                output,
                "wing_dream_notes_total{{outcome=\"{outcome}\"}} {count}"
            )?;
        }
        Ok(())
    }

    /// Dream's started sample for the shared aside family, labeled purpose="dream".
    pub fn aside_started(&self) -> u64 {
        self.aside_started
    }

    /// Dream's finished samples for the shared aside family, labeled by purpose and outcome.
    pub fn aside_finished(&self) -> [(&'static str, u64); ASIDE.len()] {
        std::array::from_fn(|index| (ASIDE[index], self.aside_finished[index]))
    }
}
