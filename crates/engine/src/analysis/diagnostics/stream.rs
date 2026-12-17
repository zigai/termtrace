use super::{
    detect_cursor_jumps, detect_dirty_discrepancies, detect_redundant_full_redraw,
    detect_transients, native_correlations_for_state, BoundedFindings, EffectEvidence, IdSample,
    ValidatedVisualManifest,
};
use crate::{
    replay::{
        trust::SourceIdentity, visit_recording_replay_range_while, ReplayVisit, SessionSource,
        ValidatedSession,
    },
    timeline::stream::TokenCursor,
    Error, Result,
};
use rusqlite::{params, Connection, OptionalExtension as _, Statement};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    slice,
    sync::atomic::AtomicBool,
};
use tempfile::TempDir;
use termtrace_evidence::{
    event_log::{EventLogCursor, EventLogSummary},
    session::SessionSnapshot,
};
use termtrace_model::execution::layout::SessionLayout;
use termtrace_model::{
    execution::event::Event,
    terminal::{
        analysis::{
            DiagnoseReport, DiagnosticCheck, DiagnosticFinding, FindingConfidence,
            NativeCorrelation, NativeEvidenceLevel,
        },
        replay::StateRecord,
        timeline::TimelineItem,
    },
};

/// Diagnose a completed source with a disk-backed intermediate index.
///
/// Every state, effect, and VT token is checked. Replay history and VT tokens are not
/// retained in memory. Each finding code lists at most 100 findings and each finding
/// at most 100 state or token IDs; the report counts what it does not list.
///
/// # Errors
/// Rejects incomplete or changing sources and replay, framing, or temporary storage errors.
pub fn diagnose_session(
    session: &Path,
    checks: Vec<DiagnosticCheck>,
    broad_change_percent: u8,
    visual_evidence: &[ValidatedVisualManifest],
) -> Result<DiagnoseReport> {
    let validated = ValidatedSession::open(session)?;
    let report = diagnose_recording(
        session,
        true,
        checks,
        broad_change_percent,
        visual_evidence,
        None,
    )?;

    validated.check()?;

    return Ok(report);
}

/// Diagnose a verified finite prefix; the report hash and count identify only that prefix.
///
/// # Errors
/// Rejects modified snapshots, malformed evidence, replay and temporary-index failures.
pub fn diagnose_snapshot(
    snapshot: &SessionSnapshot,
    checks: Vec<DiagnosticCheck>,
    broad_change_percent: u8,
) -> Result<DiagnoseReport> {
    return diagnose_recording(
        snapshot.path(),
        false,
        checks,
        broad_change_percent,
        &[],
        None,
    );
}

/// Diagnose a completed source using only evidence from events before `end_event_seq`.
///
/// # Errors
/// Same as [`diagnose_session`].
pub(crate) fn diagnose_session_before(
    session: &Path,
    checks: Vec<DiagnosticCheck>,
    broad_change_percent: u8,
    end_event_seq: Option<u64>,
) -> Result<DiagnoseReport> {
    let validated = ValidatedSession::open(session)?;
    let report = diagnose_recording(
        session,
        true,
        checks,
        broad_change_percent,
        &[],
        end_event_seq,
    )?;

    validated.check()?;

    return Ok(report);
}

fn diagnose_recording(
    session: &Path,
    completed: bool,
    mut checks: Vec<DiagnosticCheck>,
    broad_change_percent: u8,
    visual_evidence: &[ValidatedVisualManifest],
    end_event_seq: Option<u64>,
) -> Result<DiagnoseReport> {
    let before_end = |event_seq: u64| return end_event_seq.is_none_or(|end| return event_seq < end);
    let source = SourceIdentity::capture_candidate(session)?;
    let summary = EventLogSummary::read(SessionLayout::new(session).event_log())?;

    checks.sort_unstable();
    checks.dedup();

    if checks.is_empty() {
        checks = DiagnosticCheck::all();
    }

    let store = DiagnosticStore::new()?;
    let mut findings = BoundedFindings::default();

    store.connection.execute_batch("BEGIN").map_err(sql_error)?;

    let mut presented = VecDeque::<StateRecord>::new();
    let mut previous_cursor = None;
    let mut hidden = IdSample::default();
    let mut modes = IdSample::default();
    let mut palette = IdSample::default();
    let mut state_insert = store
        .connection
        .prepare("INSERT INTO states VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
        .map_err(sql_error)?;

    let mut effects = EffectEvidence::default();

    visit_recording_replay_range_while(
        if completed {
            SessionSource::Completed(session)
        } else {
            SessionSource::Prefix(session)
        },
        None,
        &AtomicBool::new(false),
        |visit| {
            let record = match visit {
                ReplayVisit::State(record, _) => record,
                ReplayVisit::Effect(record) => {
                    if before_end(record.event_seq) {
                        effects.record(&record);
                    }

                    return Ok(true);
                }
            };

            if !record.event_seq.is_none_or(before_end) {
                return Ok(false);
            }

            let record = &record;
            DiagnosticStore::insert_state(&mut state_insert, record)?;

            if checks.contains(&DiagnosticCheck::Dirty) {
                findings.detect(|found| {
                    detect_dirty_discrepancies(slice::from_ref(record), found);
                });
            }

            if checks.contains(&DiagnosticCheck::Cursor) && record.delta.cursor.is_some() {
                if let Some(previous) = previous_cursor.take() {
                    findings.detect(|found| {
                        detect_cursor_jumps(&[previous, record.clone()], found);
                    });
                }

                previous_cursor = Some(record.clone());
            }

            if checks.contains(&DiagnosticCheck::Transient)
                && !record.presented
                && !record.delta.rows.is_empty()
            {
                hidden.push(record.state_id);
            }

            if checks.contains(&DiagnosticCheck::Modes) && record.delta.modes.is_some() {
                modes.push(record.state_id);
            }

            if checks.contains(&DiagnosticCheck::Palette) && record.delta.colors.is_some() {
                palette.push(record.state_id);
            }

            if record.presented
                && (checks.contains(&DiagnosticCheck::FullRedraw)
                    || checks.contains(&DiagnosticCheck::Transient))
            {
                presented.push_back(record.clone());
                let recent = presented.make_contiguous();

                if checks.contains(&DiagnosticCheck::FullRedraw) {
                    findings.detect(|found| {
                        detect_redundant_full_redraw(recent, found);
                        found.retain(|finding| {
                            return finding.state_ids.last() == Some(&record.state_id);
                        });
                    });
                }

                if checks.contains(&DiagnosticCheck::Transient)
                    && recent.len() >= 3
                    && let Some(last_three) = recent.get(recent.len().saturating_sub(3)..)
                {
                    findings.detect(|found| detect_transients(last_three, found));
                }

                if presented.len() > 8 {
                    presented.pop_front();
                }
            }

            return Ok(true);
        },
    )?;

    drop(state_insert);

    if checks.contains(&DiagnosticCheck::Effects) {
        findings.detect(|found| effects.findings(found));
    }

    if hidden.count > 0 {
        let count = hidden.count;
        let mut facts = vec![format!(
            "{count} cell-changing states were not presentation eligible"
        )];
        let state_ids = hidden.listed("state", &mut facts);
        findings.push(finding(
            "hidden_transient",
            FindingConfidence::High,
            state_ids,
            Vec::new(),
            facts,
        ));
    }

    for (code, ids) in [("mode_churn", modes), ("palette_churn", palette)] {
        if ids.count >= 3 {
            let count = ids.count;
            let mut facts = vec![format!("{count} related semantic mutations occurred")];
            let state_ids = ids.listed("state", &mut facts);
            findings.push(finding(
                code,
                FindingConfidence::Medium,
                state_ids,
                Vec::new(),
                facts,
            ));
        }
    }

    let mut canonical = EventLogCursor::open(SessionLayout::new(session).event_log())?;
    let initial_cols = canonical.header().cols;
    let initial_rows = canonical.header().rows;

    if checks.contains(&DiagnosticCheck::QueryLoop) {
        while let Some(record) = canonical.next_record()? {
            if !before_end(record.seq) {
                break;
            }

            if let Event::QueryResponse {
                query, response, ..
            } = record.event
            {
                store.connection.execute("INSERT INTO queries VALUES (?1, ?2, 1) ON CONFLICT(query, response) DO UPDATE SET count=count+1", params![query.as_bytes(), response.as_bytes()]).map_err(sql_error)?;
            }
        }

        let mut statement = store
            .connection
            .prepare("SELECT count FROM queries WHERE count >= 3 ORDER BY query, response")
            .map_err(sql_error)?;
        let counts = statement
            .query_map([], |row| return row.get::<_, u64>(0))
            .map_err(sql_error)?;

        for count in counts {
            let count = count.map_err(sql_error)?;
            findings.push(finding(
                "repeated_query_response_loop",
                FindingConfidence::Medium,
                Vec::new(),
                Vec::new(),
                vec![format!(
                    "the same terminal query and host response occurred {count} times"
                )],
            ));
        }
    }

    if checks.contains(&DiagnosticCheck::FullRedraw) {
        let mut tokens = TokenCursor::before(session, end_event_seq)?;
        let mut token_insert = store
            .connection
            .prepare("INSERT INTO tokens VALUES (?1, ?2, ?3, ?4)")
            .map_err(sql_error)?;

        while let Some(entry) = tokens.next()? {
            if let TimelineItem::VtToken { token } = entry.item {
                let kind = match token.description.as_str() {
                    "erase display (all)" => 1,
                    "printable bytes" => 2,
                    "erase saved lines" => 3,
                    _ => continue,
                };

                let event = token.source.first().map(|segment| return segment.event_seq);
                let offset = token
                    .source
                    .iter()
                    .map(|segment| return segment.start_byte_offset)
                    .min();
                token_insert
                    .execute(params![token.token_id, kind, event, offset])
                    .map_err(sql_error)?;
            }
        }

        drop(token_insert);

        store.full_redraw(
            initial_cols,
            initial_rows,
            broad_change_percent,
            &mut findings,
        )?;
    }

    store
        .connection
        .execute_batch("COMMIT")
        .map_err(sql_error)?;

    let (mut findings, omitted_findings) = findings.finish();
    for finding in &mut findings {
        for state_id in &finding.state_ids {
            let correlations = native_correlations_for_state(
                summary.header.session_id,
                *state_id,
                visual_evidence,
            );

            if !correlations.is_empty() {
                finding.native_correlations.extend(correlations);
            } else if store
                .connection
                .query_row(
                    "SELECT presented FROM states WHERE id=?1",
                    [state_id],
                    |row| return row.get::<_, bool>(0),
                )
                .optional()
                .map_err(sql_error)?
                .unwrap_or(false)
            {
                finding.native_correlations.push(NativeCorrelation {
                    level: NativeEvidenceLevel::PresentationEligible,
                    manifest: PathBuf::new(),
                    state_id: *state_id,
                    frame: None,
                    limitation: "semantic presentation eligibility is not native-frame observation"
                        .to_owned(),
                });
            }
        }
    }

    findings.sort_by(|left, right| {
        return left
            .state_ids
            .first()
            .cmp(&right.state_ids.first())
            .then_with(|| return left.code.cmp(&right.code));
    });

    if source != SourceIdentity::capture_candidate(session)? {
        return Err(Error::invalid_replay(
            "canonical source changed during diagnosis",
        ));
    }
    return Ok(DiagnoseReport {
        format: "termtrace-diagnose".to_owned(),
        version: 3,
        session_id: summary.header.session_id,
        source_final_event_hash: summary.terminal.map_or_else(
            || return summary.header.session_manifest_hash.clone(),
            |record| return record.hash,
        ),
        source_event_count: summary.event_count,
        checks,
        broad_change_fraction: format!("{broad_change_percent}/100"),
        findings,
        omitted_findings,
        output_page: None,
    });
}

struct DiagnosticStore {
    connection: Connection,
    _directory: TempDir,
}

impl DiagnosticStore {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir().map_err(|error| {
            return Error::invalid_replay_with_source(
                "create diagnostic temporary directory",
                error,
            );
        })?;
        let connection =
            Connection::open(directory.path().join("diagnostics.sqlite3")).map_err(sql_error)?;

        connection.execute_batch("PRAGMA cache_size=-8192; PRAGMA temp_store=FILE;
            CREATE TABLE states (id INTEGER PRIMARY KEY, event INTEGER, offset INTEGER, presented INTEGER NOT NULL, changed INTEGER NOT NULL, cols INTEGER, rows INTEGER);
            CREATE INDEX states_event ON states(event, offset, id);
            CREATE TABLE tokens (id INTEGER PRIMARY KEY, kind INTEGER NOT NULL, event INTEGER, offset INTEGER);
            CREATE INDEX tokens_kind ON tokens(kind, id);
            CREATE TABLE queries (query BLOB NOT NULL, response BLOB NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(query,response)) WITHOUT ROWID;").map_err(sql_error)?;

        return Ok(Self {
            connection,
            _directory: directory,
        });
    }

    fn insert_state(statement: &mut Statement<'_>, state: &StateRecord) -> Result<()> {
        let changed = state.delta.rows.iter().fold(0_u64, |count, row| {
            return count.saturating_add(u64::try_from(row.cells.len()).unwrap_or(u64::MAX));
        });

        let cols = state.delta.geometry.map(|geometry| return geometry.0);
        let rows = state.delta.geometry.map(|geometry| return geometry.1);
        statement
            .execute(params![
                state.state_id,
                state.event_seq,
                state.event_byte_offset,
                state.presented,
                changed,
                cols,
                rows
            ])
            .map_err(sql_error)?;

        return Ok(());
    }

    fn full_redraw(
        &self,
        initial_cols: u16,
        initial_rows: u16,
        percent: u8,
        findings: &mut BoundedFindings,
    ) -> Result<()> {
        let mut statement = self
            .connection
            .prepare("SELECT id, event, offset FROM tokens WHERE kind=1 ORDER BY id")
            .map_err(sql_error)?;
        let mut clear_state = self
            .connection
            .prepare(
                "SELECT id FROM states WHERE event=?1 AND offset>=?2 ORDER BY offset, id LIMIT 1",
            )
            .map_err(sql_error)?;
        let mut repaint_statement = self
            .connection
            .prepare("SELECT id, changed, cols, rows FROM states WHERE event>=?1 AND event<=?2 ORDER BY event, offset, id")
            .map_err(sql_error)?;
        let mut printable = self
            .connection
            .prepare("SELECT id FROM tokens WHERE kind=2 AND id>=?1 ORDER BY id LIMIT 32")
            .map_err(sql_error)?;

        let mut clears = statement.query([]).map_err(sql_error)?;
        let mut repaint: Option<(u64, Repaint)> = None;

        while let Some(clear) = clears.next().map_err(sql_error)? {
            let token_id: u64 = clear.get(0).map_err(sql_error)?;
            let event: Option<u64> = clear.get(1).map_err(sql_error)?;
            let offset: Option<u64> = clear.get(2).map_err(sql_error)?;
            let state_id: Option<u64> = clear_state
                .query_row(params![event, offset], |row| return row.get(0))
                .optional()
                .map_err(sql_error)?;
            findings.push(finding(
                "full_viewport_clear",
                FindingConfidence::High,
                state_id.into_iter().collect(),
                vec![token_id],
                vec![
                    "ED 2 occurred in canonical output".to_owned(),
                    "semantic evidence does not by itself prove a visible pixel clear".to_owned(),
                ],
            ));

            let Some(event) = event else {
                continue;
            };

            // Consecutive clears in one event share the same repaint window.
            if repaint
                .as_ref()
                .is_none_or(|(cached, _)| return *cached != event)
            {
                repaint = Some((
                    event,
                    Repaint::read(&mut repaint_statement, event, initial_cols, initial_rows)?,
                ));
            }

            let Some((
                _,
                Repaint {
                    changed,
                    cells,
                    ids,
                },
            )) = repaint.as_ref()
            else {
                continue;
            };

            if changed.saturating_mul(100) >= cells.saturating_mul(u64::from(percent)) {
                let mut token_ids = printable
                    .query_map([token_id], |row| return row.get::<_, u64>(0))
                    .map_err(sql_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(sql_error)?;
                token_ids.push(token_id);

                let mut facts = vec![
                    format!("at least {changed} cell updates followed ED 2 within two events"),
                    format!("broad-change threshold was {percent}% of {cells} cells"),
                    "ordered semantic repaint evidence is not a pixel-level flicker claim"
                        .to_owned(),
                ];
                let state_ids = ids.listed("state", &mut facts);
                findings.push(finding(
                    "clear_then_repaint",
                    FindingConfidence::High,
                    state_ids,
                    token_ids,
                    facts,
                ));
            }
        }

        let mut scrollback = self
            .connection
            .prepare("SELECT id FROM tokens WHERE kind=3 ORDER BY id")
            .map_err(sql_error)?;
        let mut rows = scrollback.query([]).map_err(sql_error)?;
        let mut ids = IdSample::default();
        while let Some(row) = rows.next().map_err(sql_error)? {
            ids.push(row.get(0).map_err(sql_error)?);
        }

        if ids.count > 0 {
            let mut facts = vec!["ED 3 occurred in canonical output".to_owned()];
            let token_ids = ids.listed("token", &mut facts);
            findings.push(finding(
                "clear_scrollback",
                FindingConfidence::High,
                Vec::new(),
                token_ids,
                facts,
            ));
        }

        return Ok(());
    }
}

struct Repaint {
    changed: u64,
    cells: u64,
    ids: IdSample,
}

impl Repaint {
    fn read(
        statement: &mut Statement<'_>,
        event: u64,
        initial_cols: u16,
        initial_rows: u16,
    ) -> Result<Self> {
        let mut cols = initial_cols;
        let mut rows = initial_rows;
        let mut changed = 0_u64;
        let mut ids = IdSample::default();
        let mut states = statement
            .query(params![event, event.saturating_add(2)])
            .map_err(sql_error)?;

        while let Some(state) = states.next().map_err(sql_error)? {
            if let (Some(new_cols), Some(new_rows)) = (
                state.get::<_, Option<u16>>(2).map_err(sql_error)?,
                state.get::<_, Option<u16>>(3).map_err(sql_error)?,
            ) {
                cols = new_cols;
                rows = new_rows;
            }

            let candidate: u64 = state.get(1).map_err(sql_error)?;

            if candidate > 0 {
                changed = changed.saturating_add(candidate);
                ids.push(state.get(0).map_err(sql_error)?);
            }
        }

        return Ok(Self {
            changed,
            cells: u64::from(cols).saturating_mul(u64::from(rows)).max(1),
            ids,
        });
    }
}

fn finding(
    code: &str,
    confidence: FindingConfidence,
    state_ids: Vec<u64>,
    token_ids: Vec<u64>,
    facts: Vec<String>,
) -> DiagnosticFinding {
    return DiagnosticFinding {
        code: code.to_owned(),
        confidence,
        state_ids,
        token_ids,
        facts,
        native_correlations: Vec::new(),
    };
}

fn sql_error(error: rusqlite::Error) -> crate::Error {
    return Error::invalid_replay_with_source("diagnostic temporary index", error);
}
