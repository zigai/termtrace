use super::{
    super::{invalid_replay, json_error, timeline_event},
    seekable::{open_seekable, SeekableReader},
};
use crate::{Error, Result};
use std::{
    collections::VecDeque,
    io::BufRead as _,
    path::{Path, PathBuf},
};
use termtrace_model::{
    execution::event::EventRecord,
    terminal::{replay::SourceRange, vt::VtToken},
};

pub(super) type TimelineKey = (u64, u64, u8, u64);

/// Merge monotonically ordered canonical/control cursors instead of retaining all keys.
pub(super) struct TimelineRanks {
    canonical: VecDeque<TimelineKey>,
    canonical_count: u64,
    controls: SeekableReader,
    controls_path: PathBuf,
    control_next: Option<(TimelineKey, u64)>,
    control_count: u64,
    control_offset: u64,
    source_range: Option<SourceRange>,
    line: String,
}

impl TimelineRanks {
    pub(super) fn open(directory: &Path, source_range: Option<SourceRange>) -> Result<Self> {
        let path = directory.join(super::CONTROL_INDEX);
        let controls = open_seekable(&path, 0)?;

        let mut ranks = Self {
            canonical: VecDeque::new(),
            canonical_count: 0,
            controls,
            controls_path: path,
            control_next: None,
            control_count: 0,
            control_offset: 0,
            source_range,
            line: String::new(),
        };
        ranks.advance_control()?;
        return Ok(ranks);
    }

    // The replay pass observes each record one ahead of the record it applies. Timestamps never
    // decrease, so no unobserved record can sort before a state that replay emits.
    pub(super) fn observe(&mut self, record: &EventRecord) {
        if self
            .source_range
            .is_none_or(|range| return range.contains(record.monotonic_ns))
            && timeline_event(&record.event)
        {
            self.canonical
                .push_back((record.monotonic_ns, record.seq, 0, 0));
        }
    }

    // Fold any canonical event strictly earlier than `event_seq` into `canonical_count` so long
    // runs of canonical events between checkpoints keep O(1) memory.
    pub(super) fn retire_before(&mut self, event_seq: u64) -> Result<()> {
        while self
            .canonical
            .front()
            .is_some_and(|&(_, seq, _, _)| return seq < event_seq)
        {
            self.canonical_count = self
                .canonical_count
                .checked_add(1)
                .ok_or_else(|| return invalid_replay("canonical timeline rank overflow"))?;

            self.canonical.pop_front();
        }
        return Ok(());
    }

    fn advance_control(&mut self) -> Result<()> {
        self.line.clear();
        let bytes = self.controls.read_line(&mut self.line).map_err(|source| {
            return Error::Filesystem {
                path: self.controls_path.clone(),
                source,
            };
        })?;

        self.control_next = None;

        if bytes == 0 {
            return Ok(());
        }

        let token: VtToken = serde_json::from_str(&self.line)
            .map_err(|source| return json_error(self.controls_path.clone(), source))?;

        let first = token
            .source
            .first()
            .ok_or_else(|| return invalid_replay("control index token has no source"))?;
        self.control_next = Some((
            (first.monotonic_ns, first.event_seq, 1, token.token_id),
            self.control_offset,
        ));

        self.control_offset = self
            .control_offset
            .checked_add(u64::try_from(bytes).unwrap_or(u64::MAX))
            .ok_or_else(|| return invalid_replay("control index byte offset overflow"))?;

        return Ok(());
    }

    pub(super) fn before(
        &mut self,
        key: TimelineKey,
        state_id: u64,
        effects_before: u64,
    ) -> Result<(u64, u64, u64)> {
        while self
            .canonical
            .front()
            .is_some_and(|next| return *next < key)
        {
            self.canonical_count = self
                .canonical_count
                .checked_add(1)
                .ok_or_else(|| return invalid_replay("canonical timeline rank overflow"))?;

            self.canonical.pop_front();
        }

        while self.control_next.is_some_and(|(next, _)| return next < key) {
            self.control_count = self
                .control_count
                .checked_add(1)
                .ok_or_else(|| return invalid_replay("control timeline rank overflow"))?;
            self.advance_control()?;
        }

        let rank = state_id
            .checked_add(effects_before)
            .and_then(|rank| return rank.checked_add(self.canonical_count))
            .and_then(|rank| return rank.checked_add(self.control_count))
            .ok_or_else(|| return invalid_replay("checkpoint timeline rank overflow"))?;

        return Ok((
            rank,
            self.control_next
                .map_or(self.control_offset, |(_, offset)| return offset),
            self.control_count,
        ));
    }
}
