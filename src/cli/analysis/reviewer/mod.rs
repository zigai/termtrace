//! Read-only semantic forensic reviewer with safe terminal rendering.

use crate::cli::command::should_disable_color;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event as TerminalEvent, KeyCode,
        KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear as ClearArea, List, ListItem, Paragraph, Wrap},
    Terminal,
};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag::register as register_signal,
};
use std::{
    io::{self, Stdout},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, PoisonError,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use termtrace_engine::{
    analysis::{
        diagnostics::native_correlations_for_state,
        reviewer::{
            load_review_page, ReviewEntry, ReviewEvent, ReviewPage, ReviewQuery, ReviewViewport,
        },
    },
    observation::{semantic_state_with_hash_for_session_cancellable, StatePoint},
    Error, Result,
};
use termtrace_evidence::session::read_completion;
use termtrace_media::native_capture::validated_visual_manifests_for_state;
use termtrace_model::terminal::analysis::NativeCorrelation;

struct Endpoint {
    viewport: ReviewViewport,
    state_hash: String,
}

enum WorkKind {
    Endpoint,
    Page(ReviewQuery),
    Native(u64),
}

struct Request {
    generation: u64,
    kind: WorkKind,
    cancelled: Arc<AtomicBool>,
}

enum Loaded {
    Endpoint(Endpoint),
    Page(Option<ReviewPage>),
    Native(Vec<NativeCorrelation>),
}

#[derive(Default)]
struct Work {
    pending: Option<Request>,
    completed: Option<(u64, Result<Loaded>)>,
    stopped: bool,
}

struct ReviewWorker {
    shared: Arc<(Mutex<Work>, Condvar)>,
    running: Option<JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
    generation: u64,
}

impl ReviewWorker {
    fn start(session: PathBuf) -> Result<Self> {
        let shared = Arc::new((Mutex::new(Work::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let running = thread::Builder::new()
            .name("semantic-review-pages".to_owned())
            .spawn(move || loop {
                let (lock, changed) = &*worker_shared;
                let Ok(mut work) = lock.lock() else {
                    return;
                };

                while work.pending.is_none() && !work.stopped {
                    let Ok(next) = changed.wait(work) else {
                        return;
                    };
                    work = next;
                }

                if work.stopped {
                    return;
                }

                let Some(request) = work.pending.take() else {
                    continue;
                };
                drop(work);

                let loaded = load_work(&session, &request);

                if request.cancelled.load(Ordering::Relaxed) {
                    continue;
                }

                let Ok(mut work) = lock.lock() else {
                    return;
                };

                if !work.stopped {
                    work.completed = Some((request.generation, loaded));
                }
            })
            .map_err(terminal_error)?;

        return Ok(Self {
            shared,
            running: Some(running),
            cancelled: Arc::new(AtomicBool::new(false)),
            generation: 0,
        });
    }

    fn submit(&mut self, kind: WorkKind) -> Result<()> {
        self.cancelled.store(true, Ordering::Relaxed);
        self.cancelled = Arc::new(AtomicBool::new(false));
        self.generation = self.generation.saturating_add(1);

        let (lock, changed) = &*self.shared;
        let mut work = lock.lock().map_err(poisoned_worker)?;
        work.completed = None;
        work.pending = Some(Request {
            generation: self.generation,
            kind,
            cancelled: Arc::clone(&self.cancelled),
        });

        changed.notify_one();
        return Ok(());
    }

    fn take(&self) -> Result<Option<Loaded>> {
        if self.running.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(review_error("review page worker exited unexpectedly"));
        }

        let mut work = self.shared.0.lock().map_err(poisoned_worker)?;
        let Some((generation, result)) = work.completed.take() else {
            return Ok(None);
        };
        if generation != self.generation {
            return Ok(None);
        }
        return result.map(Some);
    }
}

impl Drop for ReviewWorker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);

        let (lock, changed) = &*self.shared;

        if let Ok(mut work) = lock.lock() {
            work.stopped = true;
            work.pending = None;

            changed.notify_one();
        }

        if let Some(running) = self.running.take() {
            let _joined = running.join();
        }
    }
}

fn load_work(session: &Path, request: &Request) -> Result<Loaded> {
    return match &request.kind {
        WorkKind::Endpoint => {
            let (state, state_hash) = semantic_state_with_hash_for_session_cancellable(
                session,
                &StatePoint::LatestPresented,
                false,
                &request.cancelled,
            )?;

            Ok(Loaded::Endpoint(Endpoint {
                viewport: ReviewViewport::from_state(&state),
                state_hash,
            }))
        }
        WorkKind::Page(query) => {
            load_review_page(session, query, &request.cancelled).map(Loaded::Page)
        }
        WorkKind::Native(state_id) => {
            let evidence =
                validated_visual_manifests_for_state(session, *state_id, &request.cancelled)
                    .map_err(|source| {
                        return Error::InvalidReplay {
                            reason: "failed to validate native visual manifests".to_owned(),
                            source: Some(Box::new(source)),
                        };
                    })?;

            let completion = read_completion(session)?;

            Ok(Loaded::Native(native_correlations_for_state(
                completion.session_id,
                *state_id,
                &evidence,
            )))
        }
    };
}

struct ReviewModel {
    worker: ReviewWorker,
    endpoint: Option<Endpoint>,
    page: Option<ReviewPage>,
    initial_query: Option<ReviewQuery>,
    last_query: Option<ReviewQuery>,
    jumped_to: Option<ReviewEvent>,
    presented_only: bool,
    search_query: Option<String>,
    show_help: bool,
    native: Vec<NativeCorrelation>,
    status: String,
}

impl ReviewModel {
    fn open(
        session: &Path,
        around_marker: Option<&str>,
        search_query: Option<&str>,
    ) -> Result<Self> {
        if let Some(query) = search_query {
            validate_search_query(query)?;
        }

        let mut worker = ReviewWorker::start(session.to_path_buf())?;
        worker.submit(WorkKind::Endpoint)?;

        return Ok(Self {
            worker,
            endpoint: None,
            page: None,
            initial_query: Some(around_marker.map_or(ReviewQuery::Final, |label| {
                return ReviewQuery::Marker(label.to_owned());
            })),
            last_query: None,
            jumped_to: None,
            presented_only: true,
            search_query: search_query.map(str::to_owned),
            show_help: false,
            native: Vec::new(),
            status: "loading session…".to_owned(),
        });
    }

    fn update(&mut self) -> Result<()> {
        match self.worker.take()? {
            Some(Loaded::Endpoint(endpoint)) => {
                self.endpoint = Some(endpoint);

                if let Some(query) = self.initial_query.take() {
                    self.query(query)?;
                }
            }
            Some(Loaded::Page(Some(page))) => {
                self.status = self.found_status(&page);
                self.jumped_to = page.event.clone().map(|event| {
                    return ReviewEvent {
                        label: self.status.clone(),
                        ..event
                    };
                });

                let selected = page.selected;
                self.page = Some(page);
                self.native.clear();
                self.worker.submit(WorkKind::Native(selected))?;
            }
            Some(Loaded::Page(None)) => self.status = self.missing_status(),
            Some(Loaded::Native(native)) => self.native = native,
            None => {}
        }

        return Ok(());
    }

    fn found_status(&self, page: &ReviewPage) -> String {
        return match (&self.last_query, &page.event) {
            (Some(ReviewQuery::Marker(_)), Some(event)) => format!("marker {}", event.label),
            (Some(ReviewQuery::Event { marker, .. }), Some(event)) => {
                format!(
                    "{} {}",
                    if *marker { "marker" } else { "input" },
                    event.label
                )
            }
            (Some(ReviewQuery::Search { query, .. }), _) => format!("match for {query:?}"),
            _ => String::new(),
        };
    }

    fn missing_status(&self) -> String {
        let direction = |forward: bool| return if forward { "later" } else { "earlier" };

        return match &self.last_query {
            Some(ReviewQuery::Event {
                forward, marker, ..
            }) => format!(
                "no {} {}",
                direction(*forward),
                if *marker { "marker" } else { "input" }
            ),
            Some(ReviewQuery::Move { forward, .. }) => format!(
                "already at the {} state",
                if *forward { "last" } else { "first" }
            ),
            Some(ReviewQuery::Search { query, .. }) => format!("no matches for {query:?}"),
            _ => "nothing to show".to_owned(),
        };
    }

    fn selected_entry(&self) -> Option<&ReviewEntry> {
        return self.page.as_ref().and_then(|page| {
            return page
                .entries
                .iter()
                .find(|entry| return entry.state_id == page.selected);
        });
    }

    fn query(&mut self, query: ReviewQuery) -> Result<()> {
        "loading…".clone_into(&mut self.status);
        self.last_query = Some(query.clone());
        self.worker.submit(WorkKind::Page(query))?;

        return Ok(());
    }

    fn move_selection(&mut self, forward: bool) -> Result<()> {
        let Some(page) = self.page.as_mut() else {
            return self.query(if forward { ReviewQuery::State(0) } else { ReviewQuery::Final });
        };
        let selected = page.selected;
        let position = page
            .entries
            .iter()
            .position(|entry| return entry.state_id == selected);

        let eligible = |entry: &&ReviewEntry| return !self.presented_only || entry.presented;
        let neighbor = position.and_then(|index| {
            if forward {
                return page
                    .entries
                    .iter()
                    .skip(index.saturating_add(1))
                    .find(eligible);
            }
            return page.entries.iter().take(index).rev().find(eligible);
        });
        if let Some(entry) = neighbor {
            let target = entry.state_id;
            page.selected = target;
            self.jumped_to = None;
            self.status.clear();
            self.native.clear();
            self.worker.submit(WorkKind::Native(target))?;

            return Ok(());
        }

        let from = page.selected;

        return self.query(ReviewQuery::Move {
            from,
            forward,
            presented_only: self.presented_only,
        });
    }

    // Steps from the event the selection came from: its state can follow the event, and stepping
    // back from that state's time would find the same event again.
    fn jump_event(&mut self, forward: bool, marker: bool) -> Result<()> {
        let from_ns = self.jumped_to.as_ref().map_or_else(
            || {
                return self
                    .selected_entry()
                    .map_or(u64::MAX, |entry| return entry.monotonic_ns);
            },
            |event| return event.monotonic_ns,
        );

        return self.query(ReviewQuery::Event {
            from_ns,
            forward,
            marker,
        });
    }

    fn jump_search(&mut self, forward: bool) -> Result<()> {
        let Some(query) = self.search_query.clone() else {
            "start with --search TEXT to jump between matches".clone_into(&mut self.status);
            return Ok(());
        };
        let from = self.selected_entry().map(|entry| return entry.state_id);

        return self.query(ReviewQuery::Search {
            from,
            forward,
            query,
        });
    }
}

struct TerminalModeGuard;

impl TerminalModeGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().map_err(terminal_error)?;

        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            EnableMouseCapture
        )
        .map_err(terminal_error)?;

        return Ok(guard);
    }
}

impl Drop for TerminalModeGuard {
    fn drop(&mut self) {
        let _leave_result = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        let _raw_result = disable_raw_mode();
    }
}

/// Run the interactive read-only semantic reviewer.
pub(in crate::cli) fn run(
    session: impl AsRef<Path>,
    around_marker: Option<&str>,
    search_query: Option<&str>,
) -> Result<ExitCode> {
    let sigint = Arc::new(AtomicBool::new(false));
    let sigterm = Arc::new(AtomicBool::new(false));

    register_signal(SIGINT, Arc::clone(&sigint)).map_err(terminal_error)?;

    register_signal(SIGTERM, Arc::clone(&sigterm)).map_err(terminal_error)?;

    let mut model = ReviewModel::open(session.as_ref(), around_marker, search_query)?;
    let _guard = TerminalModeGuard::enter()?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(io::stdout())).map_err(terminal_error)?;

    while !sigint.load(Ordering::Relaxed) && !sigterm.load(Ordering::Relaxed) {
        model.update()?;
        draw(&mut terminal, &model)?;

        if !event::poll(Duration::from_millis(30)).map_err(terminal_error)? {
            continue;
        }

        match event::read().map_err(terminal_error)? {
            TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    sigint.store(true, Ordering::Relaxed);

                    break;
                }

                match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Esc => {
                        model.worker.cancelled.store(true, Ordering::Relaxed);
                        "cancelled".clone_into(&mut model.status);
                    }
                    KeyCode::Char('j') | KeyCode::Down | KeyCode::Right => {
                        model.move_selection(true)?;
                    }
                    KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => {
                        model.move_selection(false)?;
                    }
                    KeyCode::Home | KeyCode::Char('g') => model.query(ReviewQuery::State(0))?,
                    KeyCode::End | KeyCode::Char('G') => model.query(ReviewQuery::Final)?,
                    KeyCode::Char('p') => {
                        model.presented_only = !model.presented_only;
                        if model.presented_only {
                            "skipping hidden states"
                        } else {
                            "stepping through hidden states too"
                        }
                        .clone_into(&mut model.status);
                    }
                    KeyCode::Char('m') => model.jump_event(true, true)?,
                    KeyCode::Char('M') => model.jump_event(false, true)?,
                    KeyCode::Char('i') => model.jump_event(true, false)?,
                    KeyCode::Char('I') => model.jump_event(false, false)?,
                    KeyCode::Char('n') => model.jump_search(true)?,
                    KeyCode::Char('N') => model.jump_search(false)?,
                    KeyCode::Char('?' | ':') => model.show_help = !model.show_help,
                    _ => {}
                }
            }
            TerminalEvent::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollDown => model.move_selection(true)?,
                MouseEventKind::ScrollUp => model.move_selection(false)?,
                _ => {}
            },
            _ => {}
        }
    }

    terminal.show_cursor().map_err(terminal_error)?;

    if sigint.load(Ordering::Relaxed) {
        return Ok(ExitCode::from(130));
    }
    return Ok(ExitCode::SUCCESS);
}

fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, model: &ReviewModel) -> Result<()> {
    let styles = Styles::new(!should_disable_color());

    terminal
        .draw(|frame| {
            let [body, footer] =
                Layout::vertical([Constraint::Min(4), Constraint::Length(2)]).areas(frame.area());
            let [timeline, screen, details] = Layout::horizontal([
                Constraint::Length(22),
                Constraint::Fill(1),
                Constraint::Length(36),
            ])
            .areas(body);
            frame.render_widget(timeline_widget(model, &styles, timeline.height), timeline);
            frame.render_widget(screen_widget(model, &styles), screen);
            frame.render_widget(details_widget(model, &styles), details);
            frame.render_widget(footer_widget(model, &styles), footer);

            if model.show_help {
                let area = centered(frame.area(), 50, 15);
                frame.render_widget(ClearArea, area);
                frame.render_widget(help_widget(&styles), area);
            }
        })
        .map_err(terminal_error)?;

    return Ok(());
}

struct Styles {
    label: Style,
    selected: Style,
    hidden: Style,
    changed: Style,
    matched: Style,
    keys: Style,
}

impl Styles {
    fn new(color: bool) -> Self {
        if !color {
            return Self {
                label: Style::new().add_modifier(Modifier::BOLD),
                selected: Style::new().add_modifier(Modifier::REVERSED),
                hidden: Style::new().add_modifier(Modifier::DIM),
                changed: Style::new(),
                matched: Style::new().add_modifier(Modifier::REVERSED),
                keys: Style::new().add_modifier(Modifier::BOLD),
            };
        }
        return Self {
            label: Style::new().fg(Color::Cyan),
            selected: Style::new().fg(Color::Black).bg(Color::Cyan),
            hidden: Style::new().fg(Color::DarkGray),
            changed: Style::new().fg(Color::Yellow),
            matched: Style::new().fg(Color::Black).bg(Color::Yellow),
            keys: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        };
    }
}

fn pane(title: String) -> Block<'static> {
    return Block::bordered().title(title);
}

fn timeline_widget<'model>(
    model: &'model ReviewModel,
    styles: &Styles,
    height: u16,
) -> List<'model> {
    let Some(page) = model.page.as_ref() else {
        return List::new([ListItem::new("loading…")]).block(pane(" timeline ".to_owned()));
    };

    let visible = usize::from(height.saturating_sub(2)).max(1);
    let index = page
        .entries
        .iter()
        .position(|entry| return entry.state_id == page.selected)
        .unwrap_or(0);
    let first = index
        .saturating_sub(visible / 2)
        .min(page.entries.len().saturating_sub(visible));
    let rows = page.entries.iter().skip(first).take(visible).map(|entry| {
        let text = format!(
            "{:>9} #{}{}",
            seconds(entry.monotonic_ns),
            entry.state_id,
            if entry.presented { "" } else { " (h)" }
        );

        let style = if entry.state_id == page.selected {
            styles.selected
        } else if entry.presented {
            Style::new()
        } else {
            styles.hidden
        };
        return ListItem::new(text).style(style);
    });
    return List::new(rows).block(pane(" timeline ".to_owned()));
}

fn screen_widget<'model>(model: &'model ReviewModel, styles: &Styles) -> Paragraph<'model> {
    let selected = model.selected_entry();
    let viewport = selected.map(|entry| return &entry.viewport).or_else(|| {
        return model
            .endpoint
            .as_ref()
            .map(|endpoint| return &endpoint.viewport);
    });
    let Some(viewport) = viewport else {
        return Paragraph::new("loading session…").block(pane(" screen ".to_owned()));
    };

    let changed: &[u16] = selected.map_or(&[], |entry| return &entry.dirty_rows);
    let lines: Vec<Line<'static>> = sanitize_text(&viewport.text)
        .split('\n')
        .enumerate()
        .map(|(row, text)| {
            let row_changed = u16::try_from(row).is_ok_and(|row| return changed.contains(&row));
            let mut spans = vec![if row_changed {
                Span::styled("▌", styles.changed)
            } else {
                Span::raw(" ")
            }];
            spans.extend(highlight(
                text,
                model.search_query.as_deref(),
                styles.matched,
            ));
            return Line::from(spans);
        })
        .collect();

    let title = selected.map_or_else(
        || return " screen · final ".to_owned(),
        |entry| return format!(" screen · {} ", seconds(entry.monotonic_ns)),
    );
    return Paragraph::new(lines).block(pane(title));
}

fn highlight(text: &str, query: Option<&str>, style: Style) -> Vec<Span<'static>> {
    let Some(query) = query.filter(|query| return !query.is_empty()) else {
        return vec![Span::raw(text.to_owned())];
    };

    let mut spans = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find(query) {
        let (before, matched) = rest.split_at(start);
        let (matched, after) = matched.split_at(query.len());

        spans.push(Span::raw(before.to_owned()));
        spans.push(Span::styled(matched.to_owned(), style));
        rest = after;
    }

    spans.push(Span::raw(rest.to_owned()));
    return spans;
}

fn details_widget<'model>(model: &'model ReviewModel, styles: &Styles) -> Paragraph<'model> {
    let row = |label: &'static str, value: String| {
        return Line::from(vec![
            Span::styled(format!("{label:<8} "), styles.label),
            Span::raw(value),
        ]);
    };

    let mut lines = Vec::new();

    if let Some(entry) = model.selected_entry() {
        lines.push(row(
            "state",
            format!(
                "#{} {}",
                entry.state_id,
                if entry.presented { "shown" } else { "hidden" }
            ),
        ));
        lines.push(row(
            "event",
            match (entry.event_seq, entry.event_byte_offset) {
                (None, _) => "initial".to_owned(),
                (Some(seq), Some(offset)) => format!("#{seq} at byte {offset}"),
                (Some(seq), None) => format!("#{seq}"),
            },
        ));
        lines.push(row("time", seconds(entry.monotonic_ns)));
        lines.push(row("changed", changed_rows(entry)));
        lines.push(row("cursor", cursor(&entry.viewport)));
        lines.push(row("hash", short_hash(&entry.state_hash).to_owned()));

        if let Some(event) = &model.jumped_to {
            lines.push(row("via", sanitize_text(&event.label)));
        }
    } else if let Some(endpoint) = &model.endpoint {
        lines.push(row("state", "final".to_owned()));
        lines.push(row("cursor", cursor(&endpoint.viewport)));
        lines.push(row("hash", short_hash(&endpoint.state_hash).to_owned()));
    } else {
        lines.push(Line::from("loading session…"));
    }

    lines.push(Line::default());
    lines.push(row(
        "showing",
        if model.presented_only { "shown states" } else { "all states" }.to_owned(),
    ));
    lines.push(row(
        "search",
        model.search_query.as_deref().map_or_else(
            || return "none".to_owned(),
            |query| return format!("{:?}", sanitize_text(query)),
        ),
    ));

    for correlation in &model.native {
        lines.push(row(
            "native",
            format!(
                "{:?}{}",
                correlation.level,
                correlation
                    .frame
                    .map_or_else(String::new, |frame| return format!(" frame {frame}"))
            ),
        ));
    }

    return Paragraph::new(lines)
        .block(pane(" details ".to_owned()))
        .wrap(Wrap { trim: false });
}

fn footer_widget<'model>(model: &'model ReviewModel, styles: &Styles) -> Paragraph<'model> {
    let mut keys = Vec::new();
    for (key, action) in [
        ("j/k", "step"),
        ("m/M", "marker"),
        ("i/I", "input"),
        ("n/N", "match"),
        ("p", "hidden"),
        ("?", "keys"),
        ("q", "quit"),
    ] {
        keys.push(Span::styled(format!(" {key}"), styles.keys));
        keys.push(Span::raw(format!(" {action} ")));
    }

    return Paragraph::new(vec![
        Line::from(keys),
        Line::from(format!(" {}", sanitize_text(&model.status))),
    ]);
}

fn help_widget(styles: &Styles) -> Paragraph<'static> {
    let lines: Vec<Line<'static>> = [
        ("j k ↓ ↑", "next / previous state"),
        ("g G", "first / last state (also Home End)"),
        ("m M", "next / previous marker"),
        ("i I", "next / previous input"),
        ("n N", "next / previous --search match"),
        ("p", "show or skip hidden states"),
        ("wheel", "step through states"),
        ("Esc", "cancel a slow lookup"),
        ("? :", "close this help"),
        ("q", "quit"),
    ]
    .into_iter()
    .map(|(key, action)| {
        return Line::from(vec![
            Span::styled(format!(" {key:<9} "), styles.keys),
            Span::raw(action),
        ]);
    })
    .chain([
        Line::default(),
        Line::from(" ▌ marks rows that changed in this state"),
    ])
    .collect();
    return Paragraph::new(lines).block(pane(" keys ".to_owned()));
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);

    return Rect {
        x: area.x.saturating_add(area.width.saturating_sub(width) / 2),
        y: area
            .y
            .saturating_add(area.height.saturating_sub(height) / 2),
        width,
        height,
    };
}

fn seconds(nanoseconds: u64) -> String {
    return format!(
        "{}.{:03}s",
        nanoseconds / 1_000_000_000,
        nanoseconds % 1_000_000_000 / 1_000_000
    );
}

fn short_hash(hash: &str) -> &str {
    return hash.get(..12).unwrap_or(hash);
}

fn cursor(viewport: &ReviewViewport) -> String {
    if !viewport.cursor_visible {
        return "hidden".to_owned();
    }
    return match (viewport.cursor_row, viewport.cursor_column) {
        (Some(row), Some(column)) => format!("row {row}, col {column}"),
        _ => "unknown".to_owned(),
    };
}

fn changed_rows(entry: &ReviewEntry) -> String {
    if entry.dirty == "Full" {
        return "all rows".to_owned();
    }

    let mut ranges: Vec<(u16, u16)> = Vec::new();
    for &row in &entry.dirty_rows {
        match ranges.last_mut() {
            Some((_, end)) if end.checked_add(1) == Some(row) => *end = row,
            _ => ranges.push((row, row)),
        }
    }

    if ranges.is_empty() {
        return "none".to_owned();
    }

    let ranges: Vec<String> = ranges
        .into_iter()
        .map(|(start, end)| {
            if start == end {
                return start.to_string();
            }
            return format!("{start}-{end}");
        })
        .collect();

    let noun = if entry.dirty_rows.len() == 1 { "row" } else { "rows" };
    return format!("{noun} {}", ranges.join(", "));
}

fn validate_search_query(query: &str) -> Result<()> {
    if query.is_empty() || query.len() > 4096 {
        return Err(review_error(
            "review search must contain 1 through 4096 bytes",
        ));
    }
    return Ok(());
}

fn sanitize_text(text: &str) -> String {
    return text
        .chars()
        .map(|character| {
            if character == '\n' || character == '\t' || !character.is_control() {
                return character;
            }
            return '\u{fffd}';
        })
        .collect();
}

fn terminal_error(source: io::Error) -> Error {
    return Error::Filesystem {
        path: PathBuf::from("<reviewer-terminal>"),
        source,
    };
}

fn review_error(reason: impl Into<String>) -> Error {
    return Error::InvalidReplay {
        reason: reason.into(),
        source: None,
    };
}

/// Report the review-worker lock as poisoned.
///
/// `PoisonError` owns the borrowed lock guard, so it cannot outlive this call as an error
/// source; only the poisoned state itself is reported.
fn poisoned_worker<T>(_: PoisonError<T>) -> Error {
    return review_error("review worker state poisoned");
}

#[cfg(test)]
mod tests {
    use super::sanitize_text;

    #[test]
    fn recorded_control_characters_are_inert_in_rendered_text() {
        let sanitized = sanitize_text("safe\u{1b}]52;c;payload\u{7}title\rtext");
        assert!(!sanitized.contains('\u{1b}'));
        assert!(!sanitized.contains('\u{7}'));
        assert!(!sanitized.contains('\r'));
        assert!(sanitized.contains("safe"));
    }
}
