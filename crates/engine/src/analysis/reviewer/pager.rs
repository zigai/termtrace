//! Bounded, cancellable exact semantic pages for the interactive reviewer.

use crate::{
    observation::state_text,
    replay::{
        trust::{check_cancelled, ValidatedSession},
        visit_validated_states_while, DerivedIndex, ReplaySeed, ReplayStop,
    },
    Error, Result,
};
use std::{
    collections::VecDeque,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use termtrace_evidence::event_log::EventLogCursor;
use termtrace_model::execution::layout::SessionLayout;
use termtrace_model::{
    execution::event::{Event, InputKind},
    terminal::{replay::StateRecord, state::SemanticState},
};

/// Maximum semantic boundary entries retained by a reviewer page.
pub const REVIEW_PAGE_STATES: usize = 64;
const MAX_PAGE_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Safe-to-render semantic content, independent of a replay engine's lifetime.
#[derive(Clone, Debug)]
pub struct ReviewViewport {
    /// Exact plain semantic viewport; the terminal renderer must neutralize controls.
    pub text: String,
    /// Semantic cursor row.
    pub cursor_row: Option<u16>,
    /// Semantic cursor column.
    pub cursor_column: Option<u16>,
    /// Whether the semantic cursor is visible.
    pub cursor_visible: bool,
}

impl ReviewViewport {
    /// Copy only the viewport required by the reviewer, not the full semantic grid.
    pub fn from_state(state: &SemanticState) -> Self {
        return Self {
            text: state_text(state),
            cursor_row: state.cursor.row,
            cursor_column: state.cursor.column,
            cursor_visible: state.cursor.visible,
        };
    }
}

/// One exact semantic boundary with a bounded viewport projection.
#[derive(Clone, Debug)]
pub struct ReviewEntry {
    /// Stream position of the boundary state.
    pub state_id: u64,
    /// Canonical source event, absent for the initial state.
    pub event_seq: Option<u64>,
    /// Exact byte offset inside the source output event.
    pub event_byte_offset: Option<u64>,
    /// Source event monotonic timestamp.
    pub monotonic_ns: u64,
    /// Full normalized semantic-state content hash.
    pub state_hash: String,
    /// Whether this boundary was eligible for presentation.
    pub presented: bool,
    /// Ghostty dirty classification, rendered as inert text.
    pub dirty: String,
    /// Exact dirty row numbers.
    pub dirty_rows: Vec<u16>,
    /// Selected viewport projection.
    pub viewport: ReviewViewport,
}

impl ReviewEntry {
    fn new(record: &StateRecord, state: &SemanticState) -> Self {
        return Self {
            state_id: record.state_id,
            event_seq: record.event_seq,
            event_byte_offset: record.event_byte_offset,
            monotonic_ns: record.monotonic_ns,
            state_hash: record.state_hash.clone(),
            presented: record.presented,
            dirty: format!("{:?}", record.ghostty_dirty),
            dirty_rows: record.ghostty_dirty_rows.clone(),
            viewport: ReviewViewport::from_state(state),
        };
    }
}

/// The marker or input a page was resolved from.
#[derive(Clone, Debug)]
pub struct ReviewEvent {
    /// Source event monotonic timestamp.
    pub monotonic_ns: u64,
    /// Marker label, or a printable rendering of the input.
    pub label: String,
}

/// Contiguous exact semantic entries; no sampled-away intermediate states.
#[derive(Debug)]
pub struct ReviewPage {
    /// At most `REVIEW_PAGE_STATES` consecutive entries.
    pub entries: VecDeque<ReviewEntry>,
    /// Selected stream position.
    pub selected: u64,
    /// Source event selected by a marker or input query.
    pub event: Option<ReviewEvent>,
}

/// A bounded page query. Long scans can always be cancelled by the caller.
#[derive(Clone, Debug)]
pub enum ReviewQuery {
    /// The final exact semantic boundary and its preceding page.
    Final,
    /// Page around the boundary state at an exact stream position.
    State(u64),
    /// Adjacent eligible semantic state in the requested direction.
    Move {
        /// Stream position excluded from the adjacent-state lookup.
        from: u64,
        /// Select a later position when true, or an earlier position when false.
        forward: bool,
        /// Restrict eligible states to presented boundaries when true.
        presented_only: bool,
    },
    /// Next/previous matching semantic viewport, wrapping at the source ends.
    Search {
        /// Start strictly beyond this position; `None` starts at the directional source end.
        from: Option<u64>,
        /// Search later positions when true, or earlier positions when false, wrapping if needed.
        forward: bool,
        /// Case-sensitive literal viewport substring containing 1 through 4096 UTF-8 bytes.
        query: String,
    },
    /// First state at or after the uniquely named marker.
    Marker(String),
    /// Next/previous marker or input boundary relative to a source timestamp; sleeps are not inputs.
    Event {
        /// Exclusive source monotonic timestamp in nanoseconds for the event lookup.
        from_ns: u64,
        /// Select a later event when true, or an earlier event when false, without wrapping.
        forward: bool,
        /// Select marker events when true, or input-intent events when false.
        marker: bool,
    },
}

/// Authenticate a completed source and resolve a bounded exact semantic page.
///
/// No all-state history or on-disk index is constructed. Source scans and semantic
/// replay check cancellation; unchanged output bytes remain cancellable too.
///
/// # Errors
///
/// Returns an error when `cancelled` is set, a search query is empty or longer than 4096 bytes, the
/// session is not a valid completed session or changes while it is read, or semantic replay fails.
pub fn load_review_page(
    session: &Path,
    query: &ReviewQuery,
    cancelled: &AtomicBool,
) -> Result<Option<ReviewPage>> {
    check_cancelled(Some(cancelled))?;

    let validated = ValidatedSession::open_cancellable(session, Some(cancelled))?;

    if let ReviewQuery::Search { query, .. } = query {
        super::validate_query(query)?;
    }

    let event = match query {
        ReviewQuery::Marker(_) | ReviewQuery::Event { .. } => {
            let Some(event) = event_target(session, query, cancelled)? else {
                validated.check()?;

                return Ok(None);
            };

            Some(event)
        }
        _ => None,
    };

    let seed = match query {
        ReviewQuery::Final => page_seed(&validated, None)?,
        ReviewQuery::State(id) => page_seed(&validated, Some(*id))?,
        _ => None,
    };

    let mut finder =
        TargetFinder::new(query, event.as_ref().map(|event| return event.monotonic_ns));

    let mut window = PageWindow::default();

    visit_validated_states_while(&validated, seed, cancelled, |record, state| {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(false);
        }

        let candidate = finder.visit(record, state);
        window.push(record, state, candidate);

        return Ok(!finder.complete(window.after));
    })?;

    check_cancelled(Some(cancelled))?;

    let target = match finder.finish() {
        PageTarget::Nothing => {
            validated.check()?;

            return Ok(None);
        }
        PageTarget::Final => None,
        PageTarget::State(target) => Some(target),
    };

    let entries = window.entries(target)?;

    validated.check()?;

    let selected = target.or_else(|| return entries.back().map(|entry| return entry.state_id));
    let Some(selected) = selected else {
        return Err(Error::invalid_replay(
            "completed session contains no semantic states",
        ));
    };

    if !entries
        .iter()
        .any(|entry| return entry.state_id == selected)
    {
        return Err(Error::invalid_replay(format!(
            "review state {selected} does not exist"
        )));
    }
    return Ok(Some(ReviewPage {
        entries,
        selected,
        event,
    }));
}

// A checkpoint at least a page before the selected state, so the replay skips states that cannot
// reach the page.
fn page_seed(validated: &ValidatedSession, target: Option<u64>) -> Result<Option<ReplaySeed>> {
    let Some(index) = DerivedIndex::open_validated(validated)? else {
        return Ok(None);
    };

    let mut recent = VecDeque::with_capacity(REVIEW_PAGE_STATES.saturating_add(1));

    index.visit_listed(|entry| {
        if target.is_some_and(|target| return entry.state_id > target) {
            return Ok(false);
        }

        if recent.len() > REVIEW_PAGE_STATES {
            recent.pop_front();
        }

        recent.push_back(entry.state_id);

        return Ok(true);
    })?;

    if recent.len() <= REVIEW_PAGE_STATES {
        return Ok(None);
    }

    let Some(first) = recent.front().copied() else {
        return Ok(None);
    };

    return index.seed_for(Some(ReplayStop::Position(first)));
}

enum PageTarget {
    Nothing,
    Final,
    State(u64),
}

// Picks the page target in the pass that collects the page. The latest candidate stands until
// `settled`, after which no later state can replace it.
struct TargetFinder<'query> {
    query: &'query ReviewQuery,
    event_time: Option<u64>,
    candidate: Option<u64>,
    settled: bool,
    missing: bool,
    last: Option<u64>,
    verdict: SearchVerdict,
}

impl<'query> TargetFinder<'query> {
    fn new(query: &'query ReviewQuery, event_time: Option<u64>) -> Self {
        return Self {
            query,
            event_time,
            candidate: None,
            settled: false,
            missing: false,
            last: None,
            verdict: SearchVerdict::default(),
        };
    }

    // Whether the visited state became the candidate.
    fn visit(&mut self, record: &StateRecord, state: &SemanticState) -> bool {
        let id = record.state_id;
        self.last = Some(id);

        if self.settled {
            return false;
        }

        match self.query {
            ReviewQuery::Final => return false,
            ReviewQuery::State(target) => {
                self.settled = id >= *target;
                self.missing = id > *target;

                return id == *target && self.take(id);
            }
            ReviewQuery::Move {
                from,
                forward,
                presented_only,
            } => {
                let eligible = !presented_only || record.presented;

                if *forward {
                    self.settled = id > *from && eligible;

                    return self.settled && self.take(id);
                }

                if id >= *from {
                    self.settled = true;
                    return false;
                }
                return eligible && self.take(id);
            }
            ReviewQuery::Search {
                from,
                forward,
                query,
            } => {
                // Backward, only a match before `from` settles; later matches are wrap targets.
                if !*forward
                    && from.is_some_and(|from| {
                        return id >= from
                            && self
                                .candidate
                                .is_some_and(|candidate| return candidate < from);
                    })
                {
                    self.settled = true;
                    return false;
                }

                if !self.verdict.matches(record, state, query) {
                    return false;
                }

                if *forward {
                    self.settled = from.is_none_or(|from| return id > from);

                    // The first match is the wrap-around target until a later one settles.
                    return (self.settled || self.candidate.is_none()) && self.take(id);
                }
                return self.take(id);
            }
            ReviewQuery::Marker(_) | ReviewQuery::Event { .. } => {
                self.settled = self
                    .event_time
                    .is_some_and(|time| return record.monotonic_ns >= time);

                return self.take(id);
            }
        }
    }

    fn take(&mut self, id: u64) -> bool {
        self.candidate = Some(id);
        return true;
    }

    // Whether the pass has seen everything the page needs.
    fn complete(&self, after_candidate: usize) -> bool {
        if !self.settled {
            return false;
        }

        if self.missing || self.candidate.is_none() {
            return true;
        }
        return after_candidate >= REVIEW_PAGE_STATES / 2;
    }

    fn finish(&self) -> PageTarget {
        let selected = match self.query {
            ReviewQuery::Final => return PageTarget::Final,
            ReviewQuery::State(target) => Some(*target),
            ReviewQuery::Marker(_) | ReviewQuery::Event { .. } => self.candidate.or(self.last),
            ReviewQuery::Move { .. } | ReviewQuery::Search { .. } => self.candidate,
        };
        return selected.map_or(PageTarget::Nothing, PageTarget::State);
    }
}

// Viewport text follows the grid alone, so a state whose delta leaves every row and the geometry
// unchanged shares the previous state's verdict.
#[derive(Default)]
struct SearchVerdict {
    previous: Option<bool>,
}

impl SearchVerdict {
    fn matches(&mut self, record: &StateRecord, state: &SemanticState, query: &str) -> bool {
        let verdict = match self.previous {
            Some(previous) if record.delta.rows.is_empty() && record.delta.geometry.is_none() => {
                previous
            }
            _ => state_text(state).contains(query),
        };
        self.previous = Some(verdict);
        return verdict;
    }
}

#[derive(Clone)]
struct PageCandidate {
    entry: ReviewEntry,
    bytes: usize,
}

const PAGE_BEFORE: usize = REVIEW_PAGE_STATES;
const PAGE_AFTER: usize = REVIEW_PAGE_STATES / 2;
const PAGE_SPAN: usize = PAGE_BEFORE + 1 + PAGE_AFTER;

// Viewport text is bounded and rendered as states arrive so large grids cannot exceed the page
// budget before `finish()`.
#[derive(Default)]
struct PageWindow {
    recent: VecDeque<PageCandidate>,
    recent_bytes: usize,
    candidate: Option<usize>,
    after: usize,
    pinned: Option<Vec<PageCandidate>>,
}

impl PageWindow {
    fn push(&mut self, record: &StateRecord, state: &SemanticState, candidate: bool) {
        let entry = ReviewEntry::new(record, state);
        let bytes = entry_bytes(&entry);

        while !self.recent.is_empty()
            && (self.recent.len() >= PAGE_SPAN
                || self.recent_bytes.saturating_add(bytes) > MAX_PAGE_TEXT_BYTES)
        {
            // The oldest state still belongs to the candidate's page, so keep that page whole.
            if self.pinned.is_none()
                && let Some(position) = self.candidate
                && position <= PAGE_BEFORE
                && (position == 0 || self.recent.len() >= PAGE_SPAN || self.after >= PAGE_AFTER)
            {
                let first = position.saturating_sub(PAGE_BEFORE);
                let last = position.saturating_add(PAGE_AFTER);
                let span = self
                    .recent
                    .iter()
                    .skip(first)
                    .take(last.saturating_sub(first).saturating_add(1))
                    .cloned()
                    .collect();
                self.pinned = Some(bounded_pin(span, position.saturating_sub(first)));
            }

            if let Some(evicted) = self.recent.pop_front() {
                self.recent_bytes = self.recent_bytes.saturating_sub(evicted.bytes);
            }

            self.candidate = self
                .candidate
                .and_then(|position| return position.checked_sub(1));
        }

        self.recent_bytes = self.recent_bytes.saturating_add(bytes);
        self.recent.push_back(PageCandidate { entry, bytes });

        if candidate {
            self.candidate = Some(self.recent.len().saturating_sub(1));
            self.after = 0;
            self.pinned = None;
        } else {
            self.after = self.after.saturating_add(1);
        }
    }

    fn entries(&self, target: Option<u64>) -> Result<VecDeque<ReviewEntry>> {
        let visited: Vec<&PageCandidate> = self.pinned.as_ref().map_or_else(
            || return self.recent.iter().collect(),
            |pinned| return pinned.iter().collect(),
        );

        let span = match target {
            Some(target) => {
                let Some(position) = visited
                    .iter()
                    .position(|candidate| return candidate.entry.state_id == target)
                else {
                    return Ok(VecDeque::new());
                };
                let first = position.saturating_sub(PAGE_BEFORE);
                let last = position.saturating_add(PAGE_AFTER);

                visited
                    .get(first..=last.min(visited.len().saturating_sub(1)))
                    .unwrap_or_default()
            }
            None => visited.as_slice(),
        };
        return page_entries(span, target);
    }
}

fn bounded_pin(span: Vec<PageCandidate>, target_index: usize) -> Vec<PageCandidate> {
    let mut entries: VecDeque<PageCandidate> = VecDeque::new();
    let mut retained_bytes = 0_usize;
    for (index, candidate) in span.into_iter().enumerate() {
        if index > target_index
            && (entries.len() >= REVIEW_PAGE_STATES
                || retained_bytes.saturating_add(candidate.bytes) > MAX_PAGE_TEXT_BYTES)
        {
            break;
        }

        while !entries.is_empty()
            && (entries.len() >= REVIEW_PAGE_STATES
                || retained_bytes.saturating_add(candidate.bytes) > MAX_PAGE_TEXT_BYTES)
        {
            if index <= target_index {
                if let Some(evicted) = entries.pop_front() {
                    retained_bytes = retained_bytes.saturating_sub(evicted.bytes);
                }
            } else {
                break;
            }
        }

        retained_bytes = retained_bytes.saturating_add(candidate.bytes);
        entries.push_back(candidate);
    }

    return entries.into_iter().collect();
}

// The page an unbounded forward pass would build: entries roll through the budgets, stopping at
// the target's page end or when keeping one more would evict the target.
fn page_entries(visited: &[&PageCandidate], target: Option<u64>) -> Result<VecDeque<ReviewEntry>> {
    let mut entries = VecDeque::<ReviewEntry>::new();
    let mut retained_bytes = 0_usize;
    let mut after_target = 0_usize;

    for candidate in visited {
        if target.is_some_and(|target| return candidate.entry.state_id > target) {
            if after_target == PAGE_AFTER {
                break;
            }

            after_target = after_target.saturating_add(1);
        }

        let bytes = candidate.bytes;
        if bytes > MAX_PAGE_TEXT_BYTES {
            return Err(Error::invalid_replay(
                "one semantic reviewer viewport exceeds the 16 MiB page budget",
            ));
        }

        while entries.len() >= REVIEW_PAGE_STATES
            || retained_bytes.saturating_add(bytes) > MAX_PAGE_TEXT_BYTES
        {
            if target.is_some_and(|target| {
                return entries
                    .front()
                    .is_some_and(|entry| return entry.state_id == target);
            }) {
                return Ok(entries);
            }

            if let Some(evicted) = entries.pop_front() {
                retained_bytes = retained_bytes.saturating_sub(entry_bytes(&evicted));
            }
        }

        retained_bytes = retained_bytes.saturating_add(bytes);
        entries.push_back(candidate.entry.clone());
    }

    return Ok(entries);
}

fn entry_bytes(entry: &ReviewEntry) -> usize {
    return entry
        .viewport
        .text
        .len()
        .saturating_add(entry.dirty_rows.len().saturating_mul(2));
}

fn event_target(
    session: &Path,
    query: &ReviewQuery,
    cancelled: &AtomicBool,
) -> Result<Option<ReviewEvent>> {
    let mut cursor = EventLogCursor::open(SessionLayout::new(session).event_log())?;
    let mut selected = None;
    let mut matches = 0_u64;
    while let Some(record) = cursor.next_record()? {
        if cancelled.load(Ordering::Relaxed) {
            return Err(Error::invalid_replay("review event query cancelled"));
        }

        match query {
            ReviewQuery::Marker(label) => {
                if matches!(&record.event, Event::Marker { label: value, .. } if value == label) {
                    matches = matches.saturating_add(1);
                    selected = Some(ReviewEvent {
                        monotonic_ns: record.monotonic_ns,
                        label: label.clone(),
                    });
                }
            }
            ReviewQuery::Event {
                from_ns,
                forward,
                marker,
            } => {
                let label = match &record.event {
                    Event::Marker { label, .. } if *marker => label.clone(),
                    Event::InputIntent {
                        input_kind,
                        semantic_input,
                        data,
                        ..
                    } if !*marker && *input_kind != InputKind::Sleep => {
                        input_label(*input_kind, semantic_input.as_deref(), data.as_bytes())
                    }
                    _ => continue,
                };

                if if *forward {
                    record.monotonic_ns > *from_ns
                } else {
                    record.monotonic_ns < *from_ns
                } {
                    selected = Some(ReviewEvent {
                        monotonic_ns: record.monotonic_ns,
                        label,
                    });

                    if *forward {
                        break;
                    }
                }
            }
            _ => {
                return Err(Error::invalid_replay(
                    "review event query requires an event selector",
                ));
            }
        }
    }

    if let ReviewQuery::Marker(label) = query
        && matches != 1
    {
        return Err(Error::invalid_replay(format!(
            "review marker `{label}` must occur exactly once, found {matches}"
        )));
    }
    return Ok(selected);
}

fn input_label(input_kind: InputKind, semantic_input: Option<&str>, data: &[u8]) -> String {
    const MAX_CHARS: usize = 32;

    if input_kind == InputKind::Keys
        && let Some(keys) = semantic_input
    {
        return keys.chars().take(MAX_CHARS).collect();
    }

    let escaped: String = String::from_utf8_lossy(data)
        .chars()
        .flat_map(char::escape_debug)
        .collect();

    if escaped.chars().count() <= MAX_CHARS {
        return escaped;
    }
    return escaped.chars().take(MAX_CHARS).chain(['…']).collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use termtrace_model::terminal::{replay::StateDelta, state::DirtyState};
    use termtrace_terminal::GhosttyVt;

    fn dummy_record(state_id: u64, monotonic_ns: u64) -> StateRecord {
        return StateRecord {
            state_id,
            event_seq: Some(state_id),
            event_byte_offset: None,
            monotonic_ns,
            state_hash: format!("{state_id:064x}"),
            presented: true,
            ghostty_dirty: DirtyState::Clean,
            ghostty_dirty_rows: Vec::new(),
            delta: StateDelta {
                geometry: None,
                cursor: None,
                modes: None,
                colors: None,
                active_style: None,
                metadata: None,
                rows: Vec::new(),
            },
        };
    }

    #[test]
    fn marker_and_event_target_finder_selects_first_state_at_or_after_event_time() {
        let state = GhosttyVt::new(10, 2, 0)
            .expect("terminal")
            .snapshot()
            .expect("state");

        for query in [
            ReviewQuery::Marker("target".to_owned()),
            ReviewQuery::Event {
                from_ns: 0,
                forward: true,
                marker: true,
            },
        ] {
            let mut finder = TargetFinder::new(&query, Some(500));
            let mut window = PageWindow::default();

            for step in 0..50_u64 {
                let record = dummy_record(step, (step + 1) * 100);
                let candidate = finder.visit(&record, &state);
                window.push(&record, &state, candidate);
                if finder.complete(window.after) {
                    break;
                }
            }

            let target = match finder.finish() {
                PageTarget::State(id) => id,
                other => panic!(
                    "expected PageTarget::State, got {:?}",
                    matches!(other, PageTarget::Final)
                ),
            };

            assert_eq!(
                target, 4,
                "state 4 has monotonic_ns 500; trailing context must not override it"
            );

            let entries = window.entries(Some(target)).expect("page entries");
            assert!(entries.iter().any(|entry| return entry.state_id == 4));
            assert!(entries.iter().any(|entry| return entry.state_id > 4));
        }

        // When no state reaches the event time, finish falls back to the last visited state.
        let query = ReviewQuery::Marker("late".to_owned());
        let mut finder = TargetFinder::new(&query, Some(9_999));
        for step in 0..5_u64 {
            let record = dummy_record(step, (step + 1) * 100);
            let _ = finder.visit(&record, &state);
        }

        assert!(matches!(finder.finish(), PageTarget::State(4)));
    }
}
