//! Deterministic semantic-state video scheduling and source materialization.

use crate::{
    capability::probe_semantic_video_encode, error::finish_with_cleanup, tool_probe::cached_probe,
    Error, Result,
};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex, PoisonError,
    },
    thread,
};
use termtrace_engine::{replay::visit_session_states_while, Error as EngineError};
use termtrace_evidence::{
    artifact::{finish_writer, hash_regular_file, secure_file, secure_writer, write_secure},
    event_log::{EventLog, EventLogCursor},
    session::validate_completed_session,
};
use termtrace_model::execution::layout::SessionLayout;
use termtrace_model::{
    artifact::{
        save::SemanticRasterProfile,
        semantic_video::{
            SemanticFrameSpan, SemanticVideoCanvas, SemanticVideoSourceManifest,
            SemanticVideoSourcePlan, SEMANTIC_VIDEO_VERSION,
        },
    },
    execution::event::{Event, OperationStatus},
    protocol::capability::SEMANTIC_VIDEO_CAPABILITY,
    terminal::replay::StateRecord,
    terminal::state::SemanticState,
};
use termtrace_render::{
    render_video_rgba, semantic_font_set, DirectRasterSurface, Error as RenderError,
    SEMANTIC_CELL_HEIGHT, SEMANTIC_CELL_WIDTH, SEMANTIC_PNG_RENDERER,
};

const NANOS_PER_SECOND: u64 = 1_000_000_000;
const SEMANTIC_SOURCE_FILE: &str = "semantic-source.mkv";
const MAX_RASTER_WORKERS: usize = 4;

/// Plan a bounded semantic video source from one completed session.
///
/// # Errors
///
/// Returns an error for an unsupported frame rate, missing terminal event, or
/// semantic canvas dimensions that cannot be represented by the video schema.
pub fn plan(
    session: impl AsRef<Path>,
    log: &EventLog,
    fps: u16,
    start_monotonic_ns: u64,
    end_monotonic_ns: u64,
    raster_profile: SemanticRasterProfile,
) -> Result<SemanticVideoSourcePlan> {
    let final_event = log.events.last().ok_or_else(|| {
        return video_error("semantic video requires at least one canonical event");
    })?;

    return finish_plan(
        session.as_ref(),
        fps,
        start_monotonic_ns,
        end_monotonic_ns,
        raster_profile,
        SourceGeometry {
            session_id: log.header.session_id,
            final_event_hash: final_event.hash.clone(),
            final_monotonic_ns: final_event.monotonic_ns,
            maximum: maximum_applied_geometry(log),
        },
    );
}

/// Plan a semantic video by streaming a completed source and its applied geometry.
///
/// # Errors
/// Rejects incomplete or changing sources, invalid timing, replay errors, and unsupported canvases.
pub fn plan_session(
    session: &Path,
    fps: u16,
    start_monotonic_ns: u64,
    end_monotonic_ns: u64,
    raster_profile: SemanticRasterProfile,
) -> Result<SemanticVideoSourcePlan> {
    let completion = validate_completed_session(session)?;

    let mut cursor = EventLogCursor::open(SessionLayout::new(session).event_log())?;
    let mut geometry = AppliedGeometry::new(cursor.header().cols, cursor.header().rows);
    let mut final_monotonic_ns = 0;
    while let Some(record) = cursor.next_record()? {
        final_monotonic_ns = record.monotonic_ns;
        geometry.observe(&record.event);
    }

    let verified = validate_completed_session(session)?;

    if verified.session_id != completion.session_id
        || verified.final_event_hash != completion.final_event_hash
    {
        return Err(video_error("semantic video source changed during planning"));
    }
    return finish_plan(
        session,
        fps,
        start_monotonic_ns,
        end_monotonic_ns,
        raster_profile,
        SourceGeometry {
            session_id: completion.session_id,
            final_event_hash: completion.final_event_hash,
            final_monotonic_ns,
            maximum: geometry.maximum,
        },
    );
}

struct SourceGeometry {
    session_id: uuid::Uuid,
    final_event_hash: String,
    final_monotonic_ns: u64,
    maximum: (u16, u16),
}

fn finish_plan(
    session: &Path,
    fps: u16,
    start_monotonic_ns: u64,
    end_monotonic_ns: u64,
    raster_profile: SemanticRasterProfile,
    source: SourceGeometry,
) -> Result<SemanticVideoSourcePlan> {
    if !(1..=120).contains(&fps) {
        return Err(video_error("semantic video FPS must be between 1 and 120"));
    }

    if start_monotonic_ns >= end_monotonic_ns || end_monotonic_ns > source.final_monotonic_ns {
        return Err(video_error(
            "semantic video source range must be nonempty and inside the completed session",
        ));
    }

    let (cols, rows) = source.maximum;
    let width = cols.checked_mul(SEMANTIC_CELL_WIDTH).ok_or_else(|| {
        return video_error("semantic video width exceeds the supported pixel range");
    })?;

    let height = rows.checked_mul(SEMANTIC_CELL_HEIGHT).ok_or_else(|| {
        return video_error("semantic video height exceeds the supported pixel range");
    })?;

    let frame_count =
        frame_ceil(end_monotonic_ns.saturating_sub(start_monotonic_ns), fps).saturating_add(1);

    let font_set = semantic_font_set().map_err(render_error)?;

    return Ok(SemanticVideoSourcePlan {
        version: SEMANTIC_VIDEO_VERSION,
        session: session.to_path_buf(),
        session_id: source.session_id,
        source_event_hash: source.final_event_hash,
        start_monotonic_ns,
        end_monotonic_ns,
        fps,
        frame_count,
        canvas: SemanticVideoCanvas {
            cols,
            rows,
            cell_width: SEMANTIC_CELL_WIDTH,
            cell_height: SEMANTIC_CELL_HEIGHT,
            width,
            height,
            policy: "max_grid_top_left_v1".to_owned(),
        },
        renderer: SEMANTIC_PNG_RENDERER.to_owned(),
        raster_profile,
        fonts: font_set.resources().cloned().collect(),
        font_set_blake3: font_set.font_set_blake3().to_owned(),
        scheduling_policy: "latest_presented_at_frame_start_v1".to_owned(),
    });
}

/// Materialize a lossless semantic source video and its exact state-span map.
///
/// Frames are replayed and streamed directly to FFmpeg. Only the pending
/// semantic state and current RGBA frame are retained.
///
/// # Errors
///
/// Returns an error when canonical evidence changed, replay or rendering fails,
/// or FFmpeg/FFprobe cannot produce and validate the source.
pub fn materialize(
    source: &SemanticVideoSourcePlan,
    directory: impl AsRef<Path>,
) -> Result<(PathBuf, SemanticVideoSourceManifest)> {
    validate_source_plan(source)?;

    let directory = directory.as_ref();
    let completion = validate_completed_session(&source.session)?;

    if completion.session_id != source.session_id
        || completion.final_event_hash != source.source_event_hash
    {
        return Err(video_error(
            "semantic video canonical source changed after presentation planning",
        ));
    }

    require_semantic_video_capability()?;

    let output = directory.join(SEMANTIC_SOURCE_FILE);
    drop(secure_file(&output)?);

    let stderr_path = directory.join("semantic-source-ffmpeg.log");
    let stderr_file = secure_file(&stderr_path)?;
    let spans_path = directory.join("semantic-source-map.jsonl");
    let mut spans_writer = secure_writer(&spans_path)?;
    let ffmpeg_arguments = semantic_ffmpeg_arguments(source);
    // The output name is relative so that FFmpeg writes the exact directory bytes,
    // which need not be UTF-8.
    let mut child = Command::new("ffmpeg")
        .args(&ffmpeg_arguments)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .map_err(|source_error| return filesystem_error("ffmpeg", source_error))?;
    let Some(mut stdin) = child.stdin.take() else {
        return finish_with_cleanup(
            Err(video_error("FFmpeg semantic source stdin was not created")),
            stop_ffmpeg(&mut child),
        );
    };
    let summary = match render_semantic_frames(source, &mut stdin, &mut |span| {
        return write_frame_span(&spans_path, &mut spans_writer, span);
    }) {
        Ok(summary) => summary,
        Err(error) => {
            drop(stdin);

            return finish_with_cleanup(Err(error), stop_ffmpeg(&mut child));
        }
    };
    drop(stdin);

    let status = child
        .wait()
        .map_err(|source_error| return filesystem_error("ffmpeg", source_error))?;

    if !status.success() {
        return Err(Error::ExternalCommand {
            operation: "FFmpeg semantic source export".to_owned(),
            reason: status.to_string(),
        });
    }

    let completion_after = validate_completed_session(&source.session)?;

    if completion_after.session_id != completion.session_id
        || completion_after.final_event_hash != completion.final_event_hash
    {
        return Err(video_error(
            "semantic video canonical source changed during rendering",
        ));
    }

    finish_writer(spans_writer, &spans_path)?;

    let (_, source_video_hash) = hash_regular_file(&output)?;
    let ffmpeg_version = command_version("ffmpeg")?;
    let video_probe = probe_video(&output)?;
    let manifest = SemanticVideoSourceManifest {
        version: SEMANTIC_VIDEO_VERSION,
        plan: source.clone(),
        truth_layer: "semantic_rendering".to_owned(),
        presented_state_count: summary.presented_state_count,
        rendered_state_count: summary.rendered_state_count,
        suppressed_state_count: summary.suppressed_state_count,
        pixel_stream_hash: summary.pixel_stream_hash,
        source_video_hash,
        ffmpeg_version,
        ffmpeg_arguments,
        video_probe,
    };

    let manifest_path = directory.join("semantic-source-manifest.json");
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|source_error| {
        return Error::InvalidJson {
            path: manifest_path.clone(),
            json_path: "$".to_owned(),
            source: source_error,
        };
    })?;

    write_secure(&manifest_path, &bytes)?;

    return Ok((output, manifest));
}

fn render_semantic_frames<W: Write + Send>(
    source: &SemanticVideoSourcePlan,
    output: &mut W,
    span_sink: &mut (dyn FnMut(&SemanticFrameSpan) -> Result<()> + Send),
) -> Result<FrameSummary> {
    return write_scheduled_frames(source, output, span_sink, |schedule| {
        let mut pending: Option<PendingState> = None;

        visit_session_states_while(&source.session, &AtomicBool::new(false), |record, state| {
            if !record.presented || record.monotonic_ns < source.start_monotonic_ns {
                if record.presented {
                    pending = Some(PendingState::new(record, state));
                }

                return Ok(true);
            }

            if record.monotonic_ns > source.end_monotonic_ns {
                return Ok(false);
            }

            if let Some(previous) = pending.take() {
                let boundary = source_frame_at_or_after(source, record.monotonic_ns);
                schedule.emit(previous, boundary).map_err(|error| {
                    return EngineError::InvalidReplay {
                        reason: error.to_string(),
                        source: None,
                    };
                })?;
            }

            pending = Some(PendingState::new(record, state));

            return Ok(true);
        })?;

        let Some(final_state) = pending else {
            return Err(video_error(
                "semantic replay produced no presentation-eligible state",
            ));
        };

        return schedule.emit(final_state, source.frame_count);
    });
}

struct PendingState {
    state_id: u64,
    state_hash: String,
    monotonic_ns: u64,
    state: SemanticState,
}

impl PendingState {
    fn new(record: &StateRecord, state: &SemanticState) -> Self {
        return Self {
            state_id: record.state_id,
            state_hash: record.state_hash.clone(),
            monotonic_ns: record.monotonic_ns,
            state: state.clone(),
        };
    }
}

struct FrameJob {
    sequence: u64,
    span: SemanticFrameSpan,
    // `None` repeats the previous span's pixels because both spans show the same state.
    state: Option<SemanticState>,
}

struct FrameResult {
    span: SemanticFrameSpan,
    pixels: Result<Option<Vec<u8>>>,
}

struct FrameSchedule<'schedule> {
    source: &'schedule SemanticVideoSourcePlan,
    jobs: Sender<FrameJob>,
    in_flight: Receiver<()>,
    cancelled: &'schedule AtomicBool,
    next_sequence: u64,
    next_frame: u64,
    presented_state_count: u64,
    rendered_state_count: u64,
    suppressed_state_count: u64,
    last_state_hash: Option<String>,
}

impl FrameSchedule<'_> {
    fn emit(&mut self, pending: PendingState, end_frame: u64) -> Result<()> {
        self.presented_state_count = self.presented_state_count.saturating_add(1);

        let end_frame = end_frame.min(self.source.frame_count);

        if end_frame <= self.next_frame {
            self.suppressed_state_count = self.suppressed_state_count.saturating_add(1);
            return Ok(());
        }

        if self.cancelled.load(Ordering::Acquire) {
            return Err(video_error("semantic frame scheduler cancelled"));
        }

        let repeated = self
            .last_state_hash
            .as_ref()
            .is_some_and(|hash| return *hash == pending.state_hash);

        let job = FrameJob {
            sequence: self.next_sequence,
            span: SemanticFrameSpan {
                start_frame: self.next_frame,
                end_frame,
                state_id: pending.state_id,
                state_hash: pending.state_hash.clone(),
                state_monotonic_ns: pending.monotonic_ns,
            },
            state: (!repeated).then_some(pending.state),
        };

        self.in_flight
            .recv()
            .map_err(|_error| return video_error("semantic frame writer stopped"))?;

        if self.cancelled.load(Ordering::Acquire) {
            return Err(video_error("semantic frame scheduler cancelled"));
        }

        self.jobs
            .send(job)
            .map_err(|_error| return video_error("semantic frame renderers stopped"))?;

        self.last_state_hash = Some(pending.state_hash);
        self.next_sequence = self.next_sequence.saturating_add(1);
        self.next_frame = end_frame;
        self.rendered_state_count = self.rendered_state_count.saturating_add(1);
        return Ok(());
    }
}

// Rasterization runs on a bounded pool while one consumer writes frames in schedule order, so
// the pixel stream and its hash match a sequential render. The in-flight bound caps the number
// of multi-megabyte RGBA frames held at once.
fn write_scheduled_frames<W: Write + Send>(
    source: &SemanticVideoSourcePlan,
    output: &mut W,
    span_sink: &mut (dyn FnMut(&SemanticFrameSpan) -> Result<()> + Send),
    produce: impl FnOnce(&mut FrameSchedule<'_>) -> Result<()>,
) -> Result<FrameSummary> {
    return write_scheduled_frames_with_renderer(
        source,
        output,
        span_sink,
        produce,
        |raster, _sequence, state, source| return raster.render(state, source),
    );
}

fn write_scheduled_frames_with_renderer<W: Write + Send>(
    source: &SemanticVideoSourcePlan,
    output: &mut W,
    span_sink: &mut (dyn FnMut(&SemanticFrameSpan) -> Result<()> + Send),
    produce: impl FnOnce(&mut FrameSchedule<'_>) -> Result<()>,
    render_state: impl Fn(&mut WorkerRaster, u64, SemanticState, &SemanticVideoSourcePlan) -> Result<Vec<u8>>
        + Sync,
) -> Result<FrameSummary> {
    let expected_bytes = usize::from(source.canvas.width)
        .saturating_mul(usize::from(source.canvas.height))
        .saturating_mul(4);

    let workers = thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(MAX_RASTER_WORKERS);
    let in_flight_limit = workers.saturating_mul(2);
    let (job_sender, job_receiver) = mpsc::channel::<FrameJob>();
    let (result_sender, result_receiver) = mpsc::channel::<(u64, FrameResult)>();
    let (token_sender, token_receiver) = mpsc::channel::<()>();

    for _ in 0..in_flight_limit {
        token_sender
            .send(())
            .map_err(|_error| return video_error("semantic frame scheduler stopped"))?;
    }

    let job_receiver = Mutex::new(job_receiver);
    let cancelled_flag = AtomicBool::new(false);
    let cancelled = &cancelled_flag;

    return thread::scope(|scope| {
        let renderers = (0..workers)
            .map(|_| {
                let result_sender = result_sender.clone();
                let job_receiver = &job_receiver;
                let render_state = &render_state;

                return scope.spawn(move || {
                    render_jobs(
                        job_receiver,
                        &result_sender,
                        source,
                        expected_bytes,
                        cancelled,
                        render_state,
                    );
                });
            })
            .collect::<Vec<_>>();

        drop(result_sender);

        let writer = scope.spawn(move || {
            return write_ordered_frames(
                output,
                span_sink,
                result_receiver,
                token_sender,
                cancelled,
            );
        });

        let mut schedule = FrameSchedule {
            source,
            jobs: job_sender,
            in_flight: token_receiver,
            cancelled,
            next_sequence: 0,
            next_frame: 0,
            presented_state_count: 0,
            rendered_state_count: 0,
            suppressed_state_count: 0,
            last_state_hash: None,
        };
        let produced = produce(&mut schedule);
        let FrameSchedule {
            jobs,
            in_flight,
            next_frame,
            presented_state_count,
            rendered_state_count,
            suppressed_state_count,
            ..
        } = schedule;

        drop(jobs);
        drop(in_flight);

        let mut renderer_panicked = false;
        for renderer in renderers {
            renderer_panicked |= renderer.join().is_err();
        }

        let written = writer
            .join()
            .map_err(|_panic| return video_error("semantic frame writer panicked"))?;

        if renderer_panicked {
            return Err(video_error("semantic frame renderer panicked"));
        }

        let pixel_stream_hash = written?;

        produced?;

        if next_frame != source.frame_count {
            return Err(video_error(
                "semantic frame schedule did not cover the source",
            ));
        }
        return Ok(FrameSummary {
            presented_state_count,
            rendered_state_count,
            suppressed_state_count,
            pixel_stream_hash,
        });
    });
}

struct JobGuard<'job> {
    sequence: u64,
    span: Option<SemanticFrameSpan>,
    results: &'job Sender<(u64, FrameResult)>,
    cancelled: &'job AtomicBool,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        let Some(span) = self.span.take() else {
            return;
        };
        drop(self.results.send((
            self.sequence,
            FrameResult {
                span,
                pixels: Err(video_error("semantic frame renderer panicked")),
            },
        )));

        self.cancelled.store(true, Ordering::Release);
    }
}

fn render_jobs(
    jobs: &Mutex<Receiver<FrameJob>>,
    results: &Sender<(u64, FrameResult)>,
    source: &SemanticVideoSourcePlan,
    expected_bytes: usize,
    cancelled: &AtomicBool,
    render_state: &impl Fn(
        &mut WorkerRaster,
        u64,
        SemanticState,
        &SemanticVideoSourcePlan,
    ) -> Result<Vec<u8>>,
) {
    let mut raster = WorkerRaster::default();

    loop {
        if cancelled.load(Ordering::Acquire) {
            return;
        }

        let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else {
            return;
        };

        if cancelled.load(Ordering::Acquire) {
            return;
        }

        let mut guard = JobGuard {
            sequence: job.sequence,
            span: Some(job.span),
            results,
            cancelled,
        };

        let pixels = job
            .state
            .map(|state| return render_state(&mut raster, job.sequence, state, source));

        let pixels = pixels.transpose().and_then(|pixels| {
            if pixels
                .as_ref()
                .is_some_and(|pixels| return pixels.len() != expected_bytes)
            {
                return Err(video_error(
                    "semantic renderer returned an invalid RGBA frame",
                ));
            }
            return Ok(pixels);
        });

        let Some(span) = guard.span.take() else {
            return;
        };

        let is_err = pixels.is_err();
        let result = FrameResult { span, pixels };
        let send_failed = results.send((job.sequence, result)).is_err();

        if is_err {
            cancelled.store(true, Ordering::Release);
            return;
        }

        if send_failed {
            return;
        }
    }
}

// Each worker keeps the surface of its last Direct render and redraws only the rows that differ,
// so its pixels match a full render of the same state.
#[derive(Default)]
struct WorkerRaster {
    surface: Option<(DirectRasterSurface, SemanticState)>,
}

impl WorkerRaster {
    fn render(
        &mut self,
        state: SemanticState,
        source: &SemanticVideoSourcePlan,
    ) -> Result<Vec<u8>> {
        let canvas = &source.canvas;

        if source.raster_profile != SemanticRasterProfile::Direct {
            return render_video_rgba(&state, canvas.cols, canvas.rows, source.raster_profile)
                .map_err(render_error);
        }

        if let Some((surface, previous)) = &mut self.surface
            && let Some(rows) = changed_rows(previous, &state)
        {
            surface.redraw_rows(&state, &rows).map_err(render_error)?;
            *previous = state;

            return Ok(surface.rgba().to_vec());
        }

        let surface = DirectRasterSurface::new(
            &state,
            canvas.cols,
            canvas.rows,
            1.0,
            Some(state.colors.background),
        )
        .map_err(render_error)?;
        let pixels = surface.rgba().to_vec();
        self.surface = Some((surface, state));

        return Ok(pixels);
    }
}

fn changed_rows(previous: &SemanticState, state: &SemanticState) -> Option<Vec<u16>> {
    if previous.cols != state.cols
        || previous.rows != state.rows
        || previous.colors != state.colors
        || previous.grid.len() != state.grid.len()
    {
        return None;
    }

    let mut rows = Vec::new();

    for (old, new) in previous.grid.iter().zip(&state.grid) {
        if old.row != new.row {
            return None;
        }

        if !Arc::ptr_eq(&old.cells, &new.cells) && old.cells != new.cells {
            rows.push(new.row);
        }
    }

    if previous.cursor != state.cursor {
        rows.extend(
            [previous.cursor.row, state.cursor.row]
                .into_iter()
                .flatten()
                .filter(|row| return *row < state.rows),
        );
    }

    return Some(rows);
}

fn drain_result_error(results: &Receiver<(u64, FrameResult)>) -> Error {
    while let Ok((_, result)) = results.try_recv() {
        if let Err(error) = result.pixels {
            return error;
        }
    }
    return video_error("semantic frame renderer failed");
}

fn write_ordered_frames(
    output: &mut impl Write,
    span_sink: &mut (dyn FnMut(&SemanticFrameSpan) -> Result<()> + Send),
    results: Receiver<(u64, FrameResult)>,
    in_flight: Sender<()>,
    cancelled: &AtomicBool,
) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut reordered = BTreeMap::new();
    let mut next_sequence = 0_u64;
    let mut last_pixels: Option<Vec<u8>> = None;

    while let Ok((sequence, result)) = results.recv() {
        let pixels = match result.pixels {
            Ok(pixels) => pixels,
            Err(error) => {
                cancelled.store(true, Ordering::Release);

                drop(in_flight);
                return Err(error);
            }
        };

        if cancelled.load(Ordering::Acquire) {
            drop(in_flight);
            return Err(drain_result_error(&results));
        }

        reordered.insert(sequence, (result.span, pixels));

        while let Some((span, pixels)) = reordered.remove(&next_sequence) {
            if let Some(pixels) = pixels {
                last_pixels = Some(pixels);
            }

            let Some(pixels) = last_pixels.as_deref() else {
                cancelled.store(true, Ordering::Release);

                drop(in_flight);
                return Err(video_error("semantic frame repeat has no prior frame"));
            };

            for _ in span.start_frame..span.end_frame {
                if let Err(source_error) = output.write_all(pixels) {
                    cancelled.store(true, Ordering::Release);

                    drop(in_flight);
                    return Err(filesystem_error("<ffmpeg-stdin>", source_error));
                }

                hasher.update(pixels);
            }

            if let Err(error) = span_sink(&span) {
                cancelled.store(true, Ordering::Release);

                drop(in_flight);
                return Err(error);
            }

            next_sequence = next_sequence.saturating_add(1);

            // The scheduler may already have finished, so a closed token channel is expected.
            if in_flight.send(()).is_err() && cancelled.load(Ordering::Acquire) {
                return Err(drain_result_error(&results));
            }
        }
    }

    if cancelled.load(Ordering::Acquire) {
        drop(in_flight);
        return Err(drain_result_error(&results));
    }

    if !reordered.is_empty() {
        return Err(video_error(
            "semantic frame results arrived out of schedule",
        ));
    }
    return Ok(hasher.finalize().to_hex().to_string());
}

struct FrameSummary {
    presented_state_count: u64,
    rendered_state_count: u64,
    suppressed_state_count: u64,
    pixel_stream_hash: String,
}

fn maximum_applied_geometry(log: &EventLog) -> (u16, u16) {
    let mut geometry = AppliedGeometry::new(log.header.cols, log.header.rows);
    for record in &log.events {
        geometry.observe(&record.event);
    }

    return geometry.maximum;
}

struct AppliedGeometry {
    maximum: (u16, u16),
    intents: HashMap<uuid::Uuid, (u16, u16)>,
}

impl AppliedGeometry {
    fn new(cols: u16, rows: u16) -> Self {
        return Self {
            maximum: (cols, rows),
            intents: HashMap::new(),
        };
    }

    fn observe(&mut self, event: &Event) {
        match event {
            Event::ResizeIntent {
                operation_id,
                cols,
                rows,
                ..
            } => {
                self.intents.insert(*operation_id, (*cols, *rows));
            }
            Event::ResizeResult {
                operation_id,
                status: OperationStatus::Applied,
                ..
            } => {
                if let Some((cols, rows)) = self.intents.remove(operation_id) {
                    self.maximum.0 = self.maximum.0.max(cols);
                    self.maximum.1 = self.maximum.1.max(rows);
                }
            }
            Event::ResizeResult { operation_id, .. } => {
                self.intents.remove(operation_id);
            }
            _ => {}
        }
    }
}

fn validate_source_plan(source: &SemanticVideoSourcePlan) -> Result<()> {
    let font_set = semantic_font_set().map_err(render_error)?;
    let expected_width = source.canvas.cols.checked_mul(SEMANTIC_CELL_WIDTH);
    let expected_height = source.canvas.rows.checked_mul(SEMANTIC_CELL_HEIGHT);
    let expected_frames = frame_ceil(
        source
            .end_monotonic_ns
            .saturating_sub(source.start_monotonic_ns),
        source.fps,
    )
    .saturating_add(1);

    if source.version != SEMANTIC_VIDEO_VERSION
        || !(1..=120).contains(&source.fps)
        || source.frame_count == 0
        || source.frame_count != expected_frames
        || source.end_monotonic_ns < source.start_monotonic_ns
        || source.canvas.cols == 0
        || source.canvas.rows == 0
        || source.canvas.width == 0
        || source.canvas.height == 0
        || source.canvas.cell_width != SEMANTIC_CELL_WIDTH
        || source.canvas.cell_height != SEMANTIC_CELL_HEIGHT
        || Some(source.canvas.width) != expected_width
        || Some(source.canvas.height) != expected_height
        || source.canvas.policy != "max_grid_top_left_v1"
        || source.renderer != SEMANTIC_PNG_RENDERER
        || !font_set.resources().eq(source.fonts.iter())
        || source.font_set_blake3 != font_set.font_set_blake3()
        || source.scheduling_policy != "latest_presented_at_frame_start_v1"
    {
        return Err(video_error("semantic video source plan is invalid"));
    }
    return Ok(());
}

fn source_frame_at_or_after(source: &SemanticVideoSourcePlan, monotonic_ns: u64) -> u64 {
    return frame_ceil(
        monotonic_ns.saturating_sub(source.start_monotonic_ns),
        source.fps,
    )
    .min(source.frame_count);
}

fn frame_ceil(monotonic_ns: u64, fps: u16) -> u64 {
    let scaled = u128::from(monotonic_ns).saturating_mul(u128::from(fps));
    let frames =
        scaled.saturating_add(u128::from(NANOS_PER_SECOND - 1)) / u128::from(NANOS_PER_SECOND);
    return u64::try_from(frames).unwrap_or(u64::MAX);
}

fn semantic_ffmpeg_arguments(source: &SemanticVideoSourcePlan) -> Vec<String> {
    return vec![
        "-hide_banner".to_owned(),
        "-nostdin".to_owned(),
        "-y".to_owned(),
        "-f".to_owned(),
        "rawvideo".to_owned(),
        "-pix_fmt".to_owned(),
        "rgba".to_owned(),
        "-video_size".to_owned(),
        format!("{}x{}", source.canvas.width, source.canvas.height),
        "-framerate".to_owned(),
        source.fps.to_string(),
        "-i".to_owned(),
        "pipe:0".to_owned(),
        "-an".to_owned(),
        "-frames:v".to_owned(),
        source.frame_count.to_string(),
        "-vf".to_owned(),
        "format=rgb24".to_owned(),
        "-threads".to_owned(),
        "1".to_owned(),
        "-c:v".to_owned(),
        "libx264rgb".to_owned(),
        "-crf".to_owned(),
        "0".to_owned(),
        "-preset".to_owned(),
        "ultrafast".to_owned(),
        SEMANTIC_SOURCE_FILE.to_owned(),
    ];
}

fn write_frame_span(path: &Path, writer: &mut impl Write, span: &SemanticFrameSpan) -> Result<()> {
    serde_json::to_writer(&mut *writer, span).map_err(|source_error| {
        return Error::InvalidJson {
            path: path.to_path_buf(),
            json_path: "$".to_owned(),
            source: source_error,
        };
    })?;

    writer.write_all(b"\n").map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    })?;

    return Ok(());
}

fn require_semantic_video_capability() -> Result<()> {
    command_version("ffprobe").map_err(|error| {
        return Error::CapabilityBlocked {
            id: SEMANTIC_VIDEO_CAPABILITY.to_owned(),
            code: "semantic_video_dependency_missing".to_owned(),
            detail: format!("FFprobe is unavailable: {error}"),
            remediation: "install FFmpeg with FFprobe and the libx264rgb encoder".to_owned(),
        };
    })?;

    return probe_semantic_video_encode().map_err(|detail| {
        return Error::CapabilityBlocked {
            id: SEMANTIC_VIDEO_CAPABILITY.to_owned(),
            code: "semantic_video_probe_failed".to_owned(),
            detail: format!("the libx264rgb encode probe failed: {detail}"),
            remediation: "install an FFmpeg build with the libx264rgb encoder".to_owned(),
        };
    });
}

fn command_version(command: &str) -> Result<String> {
    let stdout = cached_probe(&[command], "version", "", || {
        let output = Command::new(command)
            .arg("-version")
            .output()
            .map_err(|source_error| return filesystem_error(command, source_error))?;

        if !output.status.success() {
            return Err(Error::ExternalCommand {
                operation: "media tool version query".to_owned(),
                reason: format!(
                    "{command} -version failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        return Ok(output.stdout);
    })?;

    return Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned());
}

fn probe_video(path: &Path) -> Result<serde_json::Value> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|source_error| return filesystem_error("ffprobe", source_error))?;

    if !output.status.success() {
        return Err(Error::ExternalCommand {
            operation: "FFprobe semantic source validation".to_owned(),
            reason: format!(
                "FFprobe rejected the semantic source video: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    return serde_json::from_slice(&output.stdout).map_err(|source_error| {
        return Error::InvalidJson {
            path: PathBuf::from("<ffprobe-semantic-source>"),
            json_path: "$".to_owned(),
            source: source_error,
        };
    });
}

fn render_error(error: RenderError) -> Error {
    return video_error(format!("semantic rendering failed: {error}"));
}

fn stop_ffmpeg(child: &mut Child) -> Result<()> {
    let killed = child
        .kill()
        .map_err(|source| return filesystem_error("ffmpeg", source));
    let reaped = child
        .wait()
        .map(|_status| {})
        .map_err(|source| return filesystem_error("ffmpeg", source));

    return finish_with_cleanup(killed, reaped);
}

fn filesystem_error(path: impl Into<PathBuf>, source: io::Error) -> Error {
    return Error::Filesystem {
        path: path.into(),
        source,
    };
}

fn video_error(reason: impl Into<String>) -> Error {
    return Error::InvalidReplay {
        reason: reason.into(),
        source: None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use termtrace_model::{terminal::replay::StateDelta, terminal::state::DirtyState};
    use termtrace_terminal::GhosttyVt;

    #[test]
    fn semantic_frame_boundaries_never_anticipate_a_state() {
        assert_eq!(frame_ceil(0, 24), 0);
        assert_eq!(frame_ceil(1, 24), 1);
        assert_eq!(frame_ceil(41_666_666, 24), 1);
        assert_eq!(frame_ceil(41_666_667, 24), 2);
    }

    #[test]
    fn ordered_frame_scheduler_rasterizes_once_and_maps_the_complete_span() {
        let mut engine = GhosttyVt::new(2, 2, 0).expect("semantic engine");
        engine.write(b"A");
        let state = engine.snapshot().expect("semantic state");
        let font_set = semantic_font_set().expect("semantic font set");
        let source = SemanticVideoSourcePlan {
            version: SEMANTIC_VIDEO_VERSION,
            session: PathBuf::from("session"),
            session_id: uuid::Uuid::nil(),
            source_event_hash: "a".repeat(64),
            start_monotonic_ns: 0,
            end_monotonic_ns: 1,
            fps: 1,
            frame_count: 2,
            canvas: SemanticVideoCanvas {
                cols: 2,
                rows: 2,
                cell_width: SEMANTIC_CELL_WIDTH,
                cell_height: SEMANTIC_CELL_HEIGHT,
                width: 24,
                height: 48,
                policy: "max_grid_top_left_v1".to_owned(),
            },
            renderer: SEMANTIC_PNG_RENDERER.to_owned(),
            raster_profile: SemanticRasterProfile::Direct,
            fonts: font_set.resources().cloned().collect(),
            font_set_blake3: font_set.font_set_blake3().to_owned(),
            scheduling_policy: "latest_presented_at_frame_start_v1".to_owned(),
        };

        let record = StateRecord {
            state_id: 7,
            event_seq: Some(3),
            event_byte_offset: Some(0),
            monotonic_ns: 0,
            state_hash: "b".repeat(64),
            presented: true,
            ghostty_dirty: DirtyState::Full,
            ghostty_dirty_rows: vec![0, 1],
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

        let frame_bytes = usize::from(source.canvas.width)
            .saturating_mul(usize::from(source.canvas.height))
            .saturating_mul(4);

        let mut bytes = Vec::new();
        let mut spans = Vec::new();
        let mut collect_span = |span: &SemanticFrameSpan| {
            spans.push(span.clone());
            return Ok(());
        };
        let summary = write_scheduled_frames(&source, &mut bytes, &mut collect_span, |schedule| {
            return schedule.emit(PendingState::new(&record, &state), 2);
        })
        .expect("schedule span");

        let mut supersampled_source = source.clone();
        supersampled_source.raster_profile = SemanticRasterProfile::Supersampled2x;
        let mut supersampled_bytes = Vec::new();
        let mut discard_span = |_: &SemanticFrameSpan| return Ok(());
        let supersampled_summary = write_scheduled_frames(
            &supersampled_source,
            &mut supersampled_bytes,
            &mut discard_span,
            |schedule| {
                return schedule.emit(PendingState::new(&record, &state), 2);
            },
        )
        .expect("schedule supersampled span");

        assert_eq!(bytes.len(), frame_bytes * 2);
        assert_eq!(summary.presented_state_count, 1);
        assert_eq!(summary.rendered_state_count, 1);
        assert_eq!(summary.suppressed_state_count, 0);
        assert_eq!(
            summary.pixel_stream_hash,
            blake3::hash(&bytes).to_hex().to_string()
        );
        assert_eq!(
            supersampled_summary.pixel_stream_hash,
            blake3::hash(&supersampled_bytes).to_hex().to_string()
        );
        assert_ne!(
            summary.pixel_stream_hash,
            supersampled_summary.pixel_stream_hash
        );
        assert_eq!(spans[0].state_id, 7);
        assert_eq!((spans[0].start_frame, spans[0].end_frame), (0, 2));
    }

    #[test]
    fn parallel_frame_schedule_preserves_sequential_pixel_order() {
        let font_set = semantic_font_set().expect("semantic font set");
        let mut engine = GhosttyVt::new(2, 2, 0).expect("semantic engine");
        let mut states = Vec::new();
        for text in [&b"A"[..], b"B", b"C", b"D", b"E", b"F"] {
            engine.write(text);
            states.push(engine.snapshot().expect("semantic state"));
        }

        let source = SemanticVideoSourcePlan {
            version: SEMANTIC_VIDEO_VERSION,
            session: PathBuf::from("session"),
            session_id: uuid::Uuid::nil(),
            source_event_hash: "a".repeat(64),
            start_monotonic_ns: 0,
            end_monotonic_ns: 1,
            fps: 1,
            frame_count: 12,
            canvas: SemanticVideoCanvas {
                cols: 2,
                rows: 2,
                cell_width: SEMANTIC_CELL_WIDTH,
                cell_height: SEMANTIC_CELL_HEIGHT,
                width: 24,
                height: 48,
                policy: "max_grid_top_left_v1".to_owned(),
            },
            renderer: SEMANTIC_PNG_RENDERER.to_owned(),
            raster_profile: SemanticRasterProfile::Direct,
            fonts: font_set.resources().cloned().collect(),
            font_set_blake3: font_set.font_set_blake3().to_owned(),
            scheduling_policy: "latest_presented_at_frame_start_v1".to_owned(),
        };

        // (state index, hash label, schedule end frame); the third entry is suppressed and the
        // fifth repeats the fourth state's hash.
        let schedule = [
            (0, "s0", 2),
            (1, "s1", 3),
            (2, "s2", 3),
            (3, "s3", 6),
            (3, "s3", 8),
            (4, "s4", 9),
            (5, "s5", 12),
        ];

        let pending = |index: usize, label: &str| {
            return PendingState {
                state_id: u64::try_from(index).expect("state id"),
                state_hash: label.to_owned(),
                monotonic_ns: 0,
                state: states[index].clone(),
            };
        };

        let mut bytes = Vec::new();
        let mut spans = Vec::new();
        let mut collect_span = |span: &SemanticFrameSpan| {
            spans.push(span.clone());
            return Ok(());
        };
        let summary = write_scheduled_frames(&source, &mut bytes, &mut collect_span, |frames| {
            for (index, label, end_frame) in schedule {
                frames.emit(pending(index, label), end_frame)?;
            }
            return Ok(());
        })
        .expect("schedule frames");

        let mut expected = Vec::new();
        let mut start = 0;

        for (index, _, end_frame) in schedule {
            let pixels = render_video_rgba(&states[index], 2, 2, SemanticRasterProfile::Direct)
                .expect("render state");
            for _ in start..end_frame {
                expected.extend_from_slice(&pixels);
            }

            start = start.max(end_frame);
        }

        assert!(
            bytes == expected,
            "frame bytes differ from sequential rendering"
        );
        assert_eq!(summary.presented_state_count, 7);
        assert_eq!(summary.suppressed_state_count, 1);
        assert_eq!(summary.rendered_state_count, 6);
        assert_eq!(
            spans
                .iter()
                .map(|span| return (span.state_id, span.start_frame, span.end_frame))
                .collect::<Vec<_>>(),
            [
                (0, 0, 2),
                (1, 2, 3),
                (3, 3, 6),
                (3, 6, 8),
                (4, 8, 9),
                (5, 9, 12)
            ]
        );
    }

    // Failure cases: a worker reuses its surface across a cursor move, scroll, palette change or
    // resize and leaves stale pixels, or a Supersampled2x worker stops using its full renderer.
    #[test]
    fn worker_raster_matches_a_full_render_after_every_kind_of_change() {
        let font_set = semantic_font_set().expect("semantic font set");
        let mut engine = GhosttyVt::new(8, 3, 0).expect("semantic engine");
        let mut states = Vec::new();
        let steps: [&[u8]; 6] = [
            b"one\r\ntwo",
            b"\x1b[1;31mred\x1b[0m",
            b"\x1b[3;1H\r\nscrolled",
            b"\x1b]4;1;rgb:00/00/ff\x07\x1b[34mx",
            b"\x1b[?25l",
            b"\x1b[1;1H\x1b[2J",
        ];

        for step in steps {
            engine.write(step);
            states.push(engine.snapshot().expect("semantic state"));
        }

        engine.resize(10, 4, 8, 16).expect("resize");
        engine.write(b"wide");
        states.push(engine.snapshot().expect("resized state"));

        for raster_profile in [
            SemanticRasterProfile::Direct,
            SemanticRasterProfile::Supersampled2x,
        ] {
            let source = SemanticVideoSourcePlan {
                version: SEMANTIC_VIDEO_VERSION,
                session: PathBuf::from("session"),
                session_id: uuid::Uuid::nil(),
                source_event_hash: "a".repeat(64),
                start_monotonic_ns: 0,
                end_monotonic_ns: 1,
                fps: 1,
                frame_count: 1,
                canvas: SemanticVideoCanvas {
                    cols: 10,
                    rows: 4,
                    cell_width: SEMANTIC_CELL_WIDTH,
                    cell_height: SEMANTIC_CELL_HEIGHT,
                    width: 120,
                    height: 64,
                    policy: "max_grid_top_left_v1".to_owned(),
                },
                renderer: SEMANTIC_PNG_RENDERER.to_owned(),
                raster_profile,
                fonts: font_set.resources().cloned().collect(),
                font_set_blake3: font_set.font_set_blake3().to_owned(),
                scheduling_policy: "latest_presented_at_frame_start_v1".to_owned(),
            };

            let mut raster = WorkerRaster::default();

            for (index, state) in states.iter().enumerate() {
                let expected =
                    render_video_rgba(state, 10, 4, raster_profile).expect("full render");
                let pixels = raster
                    .render(state.clone(), &source)
                    .expect("worker render");
                assert!(
                    pixels == expected,
                    "{raster_profile:?} state {index} differs from a full render"
                );
            }
        }
    }

    #[test]
    fn materialize_writes_into_a_non_utf8_directory() {
        use std::{ffi::OsString, io, os::unix::ffi::OsStringExt};
        use termtrace_engine::recording::{record_with_output, RecordOptions};
        use termtrace_evidence::event_log::EventLog;
        use termtrace_model::execution::session::RecordingFailurePolicy;

        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let session = temporary.path().join("session");
        let options = RecordOptions {
            failure_policy: RecordingFailurePolicy::Stop,
            output_directory: session.clone(),
            creation_alias: None,
            lineage: None,
            import_provenance: None,
            tmux_pane: None,
            command: vec!["/bin/printf".into(), "semantic".into()],
            working_directory: None,
            cols: 20,
            rows: 4,
            cell_width_px: 8,
            cell_height_px: 16,
            geometry_provenance: Default::default(),
            ghostty_profile: None,
            visual_profile: None,
            term: "xterm-256color".to_owned(),
            environment: Default::default(),
            colors: Default::default(),
            forward_stdin: false,
            continue_after_output_mirror_closes: false,
            durability_policy: Default::default(),
            provenance_policy: Default::default(),
            resource_limits: Default::default(),
        };

        record_with_output(&options, &mut io::sink()).expect("record completed evidence");
        let log = EventLog::read(session.join("events.jsonl")).expect("read completed evidence");
        let end = log.events.last().expect("terminal event").monotonic_ns;
        let source = plan(&session, &log, 4, 0, end, SemanticRasterProfile::Direct)
            .expect("semantic source plan");

        let directory = temporary
            .path()
            .join(OsString::from_vec(b"staging-\xff".to_vec()));

        fs_err::create_dir(&directory).expect("non-UTF-8 directory");

        let (video, manifest) = materialize(&source, &directory).expect("materialize");
        assert_eq!(video, directory.join("semantic-source.mkv"));

        let bytes = fs_err::read(&video).expect("semantic source video");
        assert_eq!(
            manifest.source_video_hash,
            blake3::hash(&bytes).to_hex().to_string()
        );
    }

    #[test]
    fn semantic_video_frame_rendering_uses_full_truecolor_and_ansi256_resolution() {
        let mut engine = GhosttyVt::new(4, 1, 0).expect("semantic engine");
        // Cell 0: TrueColor background (123, 45, 67)
        // Cell 1: ANSI-256 color index 196 (255, 0, 0)
        engine.write(b"\x1b[48;2;123;45;67m \x1b[48;5;196m ");
        let state = engine.snapshot().expect("semantic state");
        let pixels = render_video_rgba(
            &state,
            state.cols,
            state.rows,
            SemanticRasterProfile::Direct,
        )
        .expect("render video rgba");

        let width = usize::from(state.cols) * usize::from(SEMANTIC_CELL_WIDTH);
        // Cell 0: (x in 0..12, y in 0..24), each pixel is RGBA(123, 45, 67, 255)
        for y in 0..24 {
            for x in 0..12 {
                let offset = (y * width + x) * 4;

                assert_eq!(pixels[offset], 123);
                assert_eq!(pixels[offset + 1], 45);
                assert_eq!(pixels[offset + 2], 67);
                assert_eq!(pixels[offset + 3], 255);
            }
        }

        // Cell 1: (x in 12..24, y in 0..24), each pixel is RGBA(255, 0, 0, 255)
        for y in 0..24 {
            for x in 12..24 {
                let offset = (y * width + x) * 4;

                assert_eq!(pixels[offset], 255);
                assert_eq!(pixels[offset + 1], 0);
                assert_eq!(pixels[offset + 2], 0);
                assert_eq!(pixels[offset + 3], 255);
            }
        }
    }

    #[test]
    fn scheduler_terminates_without_deadlocking_when_early_worker_panics_with_full_window() {
        use std::time::{Duration, Instant};

        let font_set = semantic_font_set().expect("semantic font set");
        let mut engine = GhosttyVt::new(2, 2, 0).expect("semantic engine");
        engine.write(b"A");
        let state = engine.snapshot().expect("semantic state");
        let frame_count = u64::try_from(MAX_RASTER_WORKERS * 2 + 4).expect("frame count fits u64");
        let source = SemanticVideoSourcePlan {
            version: SEMANTIC_VIDEO_VERSION,
            session: PathBuf::from("session"),
            session_id: uuid::Uuid::nil(),
            source_event_hash: "a".repeat(64),
            start_monotonic_ns: 0,
            end_monotonic_ns: 1,
            fps: 1,
            frame_count,
            canvas: SemanticVideoCanvas {
                cols: 2,
                rows: 2,
                cell_width: SEMANTIC_CELL_WIDTH,
                cell_height: SEMANTIC_CELL_HEIGHT,
                width: 24,
                height: 48,
                policy: "max_grid_top_left_v1".to_owned(),
            },
            renderer: SEMANTIC_PNG_RENDERER.to_owned(),
            raster_profile: SemanticRasterProfile::Direct,
            fonts: font_set.resources().cloned().collect(),
            font_set_blake3: font_set.font_set_blake3().to_owned(),
            scheduling_policy: "latest_presented_at_frame_start_v1".to_owned(),
        };

        let workers = thread::available_parallelism()
            .map_or(1, NonZeroUsize::get)
            .min(MAX_RASTER_WORKERS);
        let in_flight_limit = workers.saturating_mul(2);
        let window_filled = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut discard_span = |_: &SemanticFrameSpan| return Ok(());
            let producer_window_filled = Arc::clone(&window_filled);
            let worker_window_filled = Arc::clone(&window_filled);
            let outcome = write_scheduled_frames_with_renderer(
                &source,
                &mut bytes,
                &mut discard_span,
                |schedule| {
                    for index in 0..frame_count {
                        if index == u64::try_from(in_flight_limit).expect("limit fits u64") {
                            producer_window_filled.store(true, Ordering::Release);
                        }

                        schedule.emit(
                            PendingState {
                                state_id: index,
                                state_hash: format!("s{index}"),
                                monotonic_ns: 0,
                                state: state.clone(),
                            },
                            index + 1,
                        )?;
                    }
                    return Ok(());
                },
                move |raster, sequence, frame_state, plan| {
                    if sequence == 0 {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !worker_window_filled.load(Ordering::Acquire)
                            && Instant::now() < deadline
                        {
                            thread::sleep(Duration::from_millis(2));
                        }

                        // Let the producer enter `in_flight.recv()` on the full window.
                        thread::sleep(Duration::from_millis(10));
                        panic!("simulated early worker panic");
                    }

                    return raster.render(frame_state, plan);
                },
            );

            drop(done_tx.send(outcome));
        });

        let result = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("scheduler must terminate promptly instead of deadlocking");

        handle.join().expect("test thread completed");

        let Err(error) = result else {
            panic!("expected scheduler error after worker panic");
        };

        assert!(
            error.to_string().contains("panicked"),
            "unexpected error: {error}"
        );
    }
}
