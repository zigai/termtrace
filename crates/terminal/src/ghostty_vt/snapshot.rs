//! Semantic snapshot extraction and Ghostty formatter output.

use super::{
    state::{
        CellState, CellStyle, ColorSpec, ColorState, CursorState, CursorStyle, DirtyState, Format,
        ModeState, Rgb, RowState, SemanticState, TerminalMetadata, TerminalMode, WideKind,
    },
    sys,
    terminal::check,
};
use crate::{Error, Result};
use compact_str::CompactString;
use std::{
    ffi::c_void,
    mem::{self, size_of},
    ptr, slice, str,
};
use termtrace_model::value::ByteString;

// Bindgen cannot evaluate the casting `GHOSTTY_STYLE_FLAG_*` macros in style.h, so the bits are
// restated here.
const GHOSTTY_STYLE_FLAG_BOLD: sys::GhosttyStyleFlags = 1 << 0;
const GHOSTTY_STYLE_FLAG_ITALIC: sys::GhosttyStyleFlags = 1 << 1;
const GHOSTTY_STYLE_FLAG_FAINT: sys::GhosttyStyleFlags = 1 << 2;
const GHOSTTY_STYLE_FLAG_BLINK: sys::GhosttyStyleFlags = 1 << 3;
const GHOSTTY_STYLE_FLAG_INVERSE: sys::GhosttyStyleFlags = 1 << 4;
const GHOSTTY_STYLE_FLAG_INVISIBLE: sys::GhosttyStyleFlags = 1 << 5;
const GHOSTTY_STYLE_FLAG_STRIKETHROUGH: sys::GhosttyStyleFlags = 1 << 6;
const GHOSTTY_STYLE_FLAG_OVERLINE: sys::GhosttyStyleFlags = 1 << 7;
const GHOSTTY_STYLE_UNDERLINE_SHIFT: u32 = sys::GHOSTTY_STYLE_UNDERLINE_SHIFT;
const GHOSTTY_STYLE_UNDERLINE_MASK: sys::GhosttyStyleFlags = 0x7 << GHOSTTY_STYLE_UNDERLINE_SHIFT;

// Mode numbers with their ANSI flag, ANSI modes first, in the order snapshots list them.
const MODES: [(u16, bool); 41] = [
    (2, true),
    (4, true),
    (12, true),
    (20, true),
    (1, false),
    (3, false),
    (4, false),
    (5, false),
    (6, false),
    (7, false),
    (8, false),
    (9, false),
    (12, false),
    (25, false),
    (40, false),
    (45, false),
    (47, false),
    (66, false),
    (67, false),
    (69, false),
    (1000, false),
    (1002, false),
    (1003, false),
    (1004, false),
    (1005, false),
    (1006, false),
    (1007, false),
    (1015, false),
    (1016, false),
    (1035, false),
    (1036, false),
    (1039, false),
    (1045, false),
    (1047, false),
    (1048, false),
    (1049, false),
    (2004, false),
    (2026, false),
    (2027, false),
    (2031, false),
    (2048, false),
];

type ModeConfigs = [sys::GhosttyTerminalModeConfig; MODES.len()];

pub(super) struct Snapshot<'engine> {
    terminal: sys::GhosttyTerminal,
    render: &'engine mut sys::GhosttyRenderState,
    iterators: &'engine mut RenderIterators,
    last_snapshot: &'engine mut Option<SemanticState>,
    unmarked_rows: &'engine mut bool,
}

impl<'engine> Snapshot<'engine> {
    pub(super) fn new(
        terminal: sys::GhosttyTerminal,
        render: &'engine mut sys::GhosttyRenderState,
        iterators: &'engine mut RenderIterators,
        last_snapshot: &'engine mut Option<SemanticState>,
        unmarked_rows: &'engine mut bool,
    ) -> Self {
        return Self {
            terminal,
            render,
            iterators,
            last_snapshot,
            unmarked_rows,
        };
    }

    pub(super) fn snapshot(&mut self) -> Result<SemanticState> {
        if let Some(state) = self.snapshot_if_changed()? {
            return Ok(state);
        }

        let mut state = self.last_snapshot.as_ref().cloned().ok_or_else(|| {
            return invalid_snapshot("unchanged terminal has no prior snapshot");
        })?;
        state.dirty = DirtyState::Clean;

        state.dirty_rows.clear();

        for row in &mut state.grid {
            row.dirty = false;
        }

        return Ok(state);
    }

    pub(super) fn snapshot_if_changed(&mut self) -> Result<Option<SemanticState>> {
        check("update render state", unsafe {
            sys::ghostty_render_state_update(*self.render, self.terminal)
        })?;

        let unmarked_rows = mem::take(self.unmarked_rows);
        let render = RenderView::read(*self.render)?;
        let terminal = TerminalView::read(self.terminal)?;
        let mode_configs = read_modes(self.terminal)?;
        let mut dirty = render.dirty;
        let (cols, rows) = (render.cols, render.rows);
        let cursor = render.cursor()?;
        let active_style = decode_style(terminal.style)?;

        if dirty == DirtyState::Clean
            && !unmarked_rows
            && let Some(state) = self.last_snapshot.as_mut()
            && state.cols == cols
            && state.rows == rows
        {
            let modes_unchanged = modes_match(&state.modes, &mode_configs);
            let metadata_unchanged = terminal.metadata_matches(&state.metadata)?;

            if modes_unchanged
                && metadata_unchanged
                && state.cursor == cursor
                && render.colors_match(&state.colors)
                && state.active_style == active_style
            {
                return Ok(None);
            }

            reset_render_dirty(*self.render)?;
            state.cursor = cursor;
            render.refresh_colors(&mut state.colors);

            if !modes_unchanged {
                state.modes = mode_state_of(&mode_configs);
            }

            if !metadata_unchanged {
                state.metadata = terminal.metadata()?;
            }

            state.active_style = active_style;
            state.dirty = DirtyState::Clean;
            state.dirty_rows.clear();

            for row in &mut state.grid {
                row.dirty = false;
            }

            return Ok(Some(state.clone()));
        }

        // Ghostty refreshes the default and cursor colors on every update without marking
        // anything dirty; only palette changes do.
        let colors = render.color_state(
            self.last_snapshot
                .as_ref()
                .filter(|_| return dirty == DirtyState::Clean)
                .map(|state| return &state.colors),
        );

        let metadata = terminal.metadata()?;
        let modes = mode_state_of(&mode_configs);
        let previous = self.last_snapshot.as_ref();
        let grid = if unmarked_rows {
            fresh_grid(
                self.terminal,
                self.render,
                self.iterators,
                (cols, rows),
                &mut dirty,
                previous,
            )?
        } else {
            read_grid(*self.render, self.iterators, (cols, rows), dirty, previous)?
        };

        let dirty_rows = grid
            .iter()
            .filter_map(|row| return row.dirty.then_some(row.row))
            .collect();

        reset_render_dirty(*self.render)?;

        let state = SemanticState {
            cols,
            rows,
            dirty,
            dirty_rows,
            cursor,
            modes,
            colors,
            active_style,
            metadata,
            grid,
        };

        if previous.is_some_and(|previous| return semantic_content_eq(previous, &state)) {
            return Ok(None);
        }

        *self.last_snapshot = Some(state.clone());

        return Ok(Some(state));
    }
}

pub(super) fn format(terminal: sys::GhosttyTerminal, format: Format) -> Result<Vec<u8>> {
    let emit = match format {
        Format::Plain => sys::GhosttyFormatterFormat_GHOSTTY_FORMATTER_FORMAT_PLAIN,
        Format::Vt => sys::GhosttyFormatterFormat_GHOSTTY_FORMATTER_FORMAT_VT,
        Format::Html => sys::GhosttyFormatterFormat_GHOSTTY_FORMATTER_FORMAT_HTML,
    };

    let formatter = Formatter::new(terminal)?;
    formatter.set(
        "set formatter output format",
        sys::GhosttyFormatterOption_GHOSTTY_FORMATTER_OPT_EMIT,
        &emit,
    )?;
    formatter.set(
        "set formatter unwrap",
        sys::GhosttyFormatterOption_GHOSTTY_FORMATTER_OPT_UNWRAP,
        &false,
    )?;
    formatter.set(
        "set formatter trim",
        sys::GhosttyFormatterOption_GHOSTTY_FORMATTER_OPT_TRIM,
        &true,
    )?;

    let extras: sys::GhosttyFormatterExtras = sys::GHOSTTY_FORMATTER_EXTRAS_ALL;
    formatter.set(
        "set formatter extras",
        sys::GhosttyFormatterOption_GHOSTTY_FORMATTER_OPT_EXTRAS,
        &extras,
    )?;
    return formatter.output();
}

// Batches Ghostty `_get_multi` queries; each query is a key, its output, and the operation
// named when that key fails. Ghostty stops at the first failing key and reports its index.
fn get_multi<K: Copy, const N: usize>(
    queries: [(K, *mut c_void, &'static str); N],
    get: impl FnOnce(usize, *const K, *mut *mut c_void, *mut usize) -> sys::GhosttyResult,
) -> Result<()> {
    let keys = queries.map(|(key, _, _)| return key);
    let mut values = queries.map(|(_, value, _)| return value);

    let mut written = 0_usize;
    let result = get(N, keys.as_ptr(), values.as_mut_ptr(), &raw mut written);
    if result == sys::GhosttyResult_GHOSTTY_SUCCESS {
        return Ok(());
    }

    let operation = queries
        .get(written)
        .map_or("get multiple values", |&(_, _, operation)| return operation);
    return Err(Error::GhosttyVt { operation, result });
}

struct RenderView {
    dirty: DirtyState,
    cols: u16,
    rows: u16,
    cursor: sys::GhosttyRenderStateCursor,
    colors: sys::GhosttyRenderStateColors,
}

impl RenderView {
    fn read(render: sys::GhosttyRenderState) -> Result<Self> {
        let mut dirty: sys::GhosttyRenderStateDirty = 0;
        let mut cols = 0_u16;
        let mut rows = 0_u16;
        let mut cursor = sys::GhosttyRenderStateCursor {
            size: size_of::<sys::GhosttyRenderStateCursor>(),
            ..Default::default()
        };

        let mut colors = sys::GhosttyRenderStateColors {
            size: size_of::<sys::GhosttyRenderStateColors>(),
            ..Default::default()
        };
        get_multi(
            [
                (
                    sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_DIRTY,
                    (&raw mut dirty).cast::<c_void>(),
                    "get dirty state",
                ),
                (
                    sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLS,
                    (&raw mut cols).cast::<c_void>(),
                    "get columns",
                ),
                (
                    sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROWS,
                    (&raw mut rows).cast::<c_void>(),
                    "get rows",
                ),
                (
                    sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR,
                    (&raw mut cursor).cast::<c_void>(),
                    "get cursor",
                ),
                (
                    sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_COLORS,
                    (&raw mut colors).cast::<c_void>(),
                    "get render colors",
                ),
            ],
            |count, keys, values, written| {
                return unsafe {
                    sys::ghostty_render_state_get_multi(render, count, keys, values, written)
                };
            },
        )?;

        return Ok(Self {
            dirty: decode_dirty_state(dirty)?,
            cols,
            rows,
            cursor,
            colors,
        });
    }

    fn cursor(&self) -> Result<CursorState> {
        let cursor = &self.cursor;
        let in_viewport = cursor.viewport_has_value;

        return Ok(CursorState {
            visible: cursor.visible,
            blinking: cursor.blinking,
            in_viewport,
            column: in_viewport.then_some(cursor.viewport_x),
            row: in_viewport.then_some(cursor.viewport_y),
            wide_tail: in_viewport.then_some(cursor.wide_tail),
            style: decode_cursor_style(cursor.visual_style)?,
        });
    }

    fn cursor_color(&self) -> Option<Rgb> {
        return self
            .colors
            .cursor_has_value
            .then(|| return self.colors.cursor.into());
    }

    fn colors_match(&self, previous: &ColorState) -> bool {
        return previous.background == Rgb::from(self.colors.background)
            && previous.foreground == Rgb::from(self.colors.foreground)
            && previous.cursor == self.cursor_color();
    }

    fn refresh_colors(&self, colors: &mut ColorState) {
        colors.background = self.colors.background.into();
        colors.foreground = self.colors.foreground.into();
        colors.cursor = self.cursor_color();
    }

    fn color_state(&self, unchanged_palette: Option<&ColorState>) -> ColorState {
        return ColorState {
            background: self.colors.background.into(),
            foreground: self.colors.foreground.into(),
            cursor: self.cursor_color(),
            palette: unchanged_palette.map_or_else(
                || {
                    return self
                        .colors
                        .palette
                        .iter()
                        .copied()
                        .map(Into::into)
                        .collect();
                },
                |previous| return previous.palette.clone(),
            ),
        };
    }
}

struct TerminalView {
    style: sys::GhosttyStyle,
    title: sys::GhosttyString,
    working_directory: sys::GhosttyString,
}

impl TerminalView {
    fn read(terminal: sys::GhosttyTerminal) -> Result<Self> {
        let mut view = Self {
            style: sys::GhosttyStyle::default(),
            title: sys::GhosttyString::default(),
            working_directory: sys::GhosttyString::default(),
        };
        get_multi(
            [
                (
                    sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_CURSOR_SGR_STYLE,
                    (&raw mut view.style).cast::<c_void>(),
                    "get active cursor style",
                ),
                (
                    sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_TITLE,
                    (&raw mut view.title).cast::<c_void>(),
                    "get terminal title",
                ),
                (
                    sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_PWD,
                    (&raw mut view.working_directory).cast::<c_void>(),
                    "get terminal working directory",
                ),
            ],
            |count, keys, values, written| {
                return unsafe {
                    sys::ghostty_terminal_get_multi(terminal, count, keys, values, written)
                };
            },
        )?;
        return Ok(view);
    }

    fn metadata_matches(&self, previous: &TerminalMetadata) -> Result<bool> {
        return Ok(previous.title.as_bytes() == terminal_bytes(&self.title)?
            && previous.working_directory.as_bytes() == terminal_bytes(&self.working_directory)?);
    }

    fn metadata(&self) -> Result<TerminalMetadata> {
        return Ok(TerminalMetadata {
            title: ByteString::new(terminal_bytes(&self.title)?.to_vec()),
            working_directory: ByteString::new(terminal_bytes(&self.working_directory)?.to_vec()),
        });
    }
}

// Ghostty keeps a terminal string until the terminal next changes, which no snapshot does.
fn terminal_bytes(value: &sys::GhosttyString) -> Result<&[u8]> {
    if value.len == 0 {
        return Ok(&[]);
    }

    if value.ptr.is_null() {
        return Err(invalid_snapshot(
            "terminal string has a non-zero length and null pointer",
        ));
    }
    return Ok(unsafe { slice::from_raw_parts(value.ptr, value.len) });
}

fn mode_key(number: u16, ansi: bool) -> sys::GhosttyMode {
    return (number & 0x7fff) | (u16::from(ansi) << 15);
}

fn read_modes(terminal: sys::GhosttyTerminal) -> Result<ModeConfigs> {
    let mut configs = MODES.map(|(number, ansi)| {
        return sys::GhosttyTerminalModeConfig {
            mode: mode_key(number, ansi),
            value: false,
        };
    });

    let keys = [sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MODE; MODES.len()];
    let mut values = [ptr::null_mut::<c_void>(); MODES.len()];
    for (value, config) in values.iter_mut().zip(&mut configs) {
        *value = (&raw mut *config).cast::<c_void>();
    }

    check("get terminal mode", unsafe {
        sys::ghostty_terminal_get_multi(
            terminal,
            keys.len(),
            keys.as_ptr(),
            values.as_mut_ptr(),
            ptr::null_mut(),
        )
    })?;

    return Ok(configs);
}

fn modes_match(previous: &ModeState, configs: &ModeConfigs) -> bool {
    return previous.values.len() == MODES.len()
        && previous.values.iter().zip(MODES).zip(configs).all(
            |((mode, (number, ansi)), config)| {
                return mode.number == number && mode.ansi == ansi && mode.enabled == config.value;
            },
        );
}

fn mode_state_of(configs: &ModeConfigs) -> ModeState {
    let mut state = ModeState {
        synchronized_output: false,
        alternate_screen: false,
        wraparound: false,
        bracketed_paste: false,
        values: Vec::with_capacity(MODES.len()),
    };
    for ((number, ansi), config) in MODES.into_iter().zip(configs) {
        let enabled = config.value;

        if !ansi {
            match number {
                2026 => state.synchronized_output = enabled,
                47 | 1047 | 1049 => state.alternate_screen |= enabled,
                7 => state.wraparound = enabled,
                2004 => state.bracketed_paste = enabled,
                _ => {}
            }
        }

        state.values.push(TerminalMode {
            number,
            ansi,
            enabled,
        });
    }

    return state;
}

pub(super) fn mode_state(terminal: sys::GhosttyTerminal) -> Result<ModeState> {
    return Ok(mode_state_of(&read_modes(terminal)?));
}

fn decode_dirty_state(dirty: sys::GhosttyRenderStateDirty) -> Result<DirtyState> {
    match dirty {
        sys::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE => {
            return Ok(DirtyState::Clean);
        }
        sys::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => {
            return Ok(DirtyState::Partial);
        }
        sys::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FULL => {
            return Ok(DirtyState::Full);
        }
        result => {
            return Err(Error::GhosttyVt {
                operation: "decode dirty state",
                result: result.cast_signed(),
            });
        }
    }
}

fn read_grid(
    render: sys::GhosttyRenderState,
    iterators: &mut RenderIterators,
    (cols, rows): (u16, u16),
    dirty: DirtyState,
    previous: Option<&SemanticState>,
) -> Result<Vec<RowState>> {
    let reusable = previous.filter(|state| return state.cols == cols && state.rows == rows);

    if dirty == DirtyState::Clean
        && let Some(previous) = reusable
    {
        let mut grid = previous.grid.clone();
        for row in &mut grid {
            row.dirty = false;
        }

        return Ok(grid);
    }

    iterators.populate(render)?;
    let grid = match reusable {
        Some(previous) if dirty == DirtyState::Partial => {
            let mut grid = previous.grid.clone();
            for row in &mut grid {
                row.dirty = false;
            }

            // Partial dirtiness lets Ghostty skip clean rows, which keep their previous value.
            let mut y = 0_u16;

            while unsafe {
                sys::ghostty_render_state_row_iterator_next_dirty(iterators.row, &raw mut y)
            } {
                let row_state = iterators.read_row(y, cols)?;
                let slot = grid.get_mut(usize::from(y)).ok_or_else(|| {
                    return invalid_snapshot("dirty row is outside the viewport");
                })?;
                *slot = row_state;
            }

            // Erasing a soft-wrapped predecessor row clears its wrap and the next row's
            // `wrap_continuation` without marking the next row dirty in Ghostty.
            for index in 1..grid.len() {
                let (before, after) = grid.split_at_mut(index);

                if let (Some(previous), Some(row)) = (before.last(), after.first_mut())
                    && previous.dirty
                    && !row.dirty
                    && !previous.soft_wrapped
                {
                    row.wrap_continuation = false;
                }
            }

            grid
        }
        _ => iterators.all_rows(cols)?,
    };

    if grid.len() != usize::from(rows) {
        return Err(invalid_snapshot(
            "render row count differs from terminal rows",
        ));
    }

    check("clean render state", unsafe {
        sys::ghostty_render_state_clean(render)
    })?;

    return Ok(grid);
}

// While grapheme clustering is off, Ghostty attaches a zero-width codepoint to the previous
// cell without marking its row dirty, so the render state can keep a stale copy of that row.
// A fresh render state reads every row; a row is dirty when Ghostty marked it or when it
// differs from the previous snapshot. The fresh state then replaces the stale one.
fn fresh_grid(
    terminal: sys::GhosttyTerminal,
    render: &mut sys::GhosttyRenderState,
    iterators: &mut RenderIterators,
    (cols, rows): (u16, u16),
    dirty: &mut DirtyState,
    previous: Option<&SemanticState>,
) -> Result<Vec<RowState>> {
    let reusable = previous.filter(|state| return state.cols == cols && state.rows == rows);
    let marked = if *dirty == DirtyState::Clean && reusable.is_some() {
        Vec::new()
    } else {
        iterators.populate(*render)?;

        iterators.row_marks()?
    };

    let mut fresh = RenderStateHandle::new()?;
    check("update render state", unsafe {
        sys::ghostty_render_state_update(fresh.0, terminal)
    })?;

    iterators.populate(fresh.0)?;
    let mut grid = iterators.all_rows(cols)?;

    if grid.len() != usize::from(rows) {
        return Err(invalid_snapshot(
            "render row count differs from terminal rows",
        ));
    }

    check("clean render state", unsafe {
        sys::ghostty_render_state_clean(fresh.0)
    })?;

    reset_render_dirty(fresh.0)?;
    mem::swap(render, &mut fresh.0);

    for row in &mut grid {
        let index = usize::from(row.row);
        let changed = reusable
            .and_then(|previous| return previous.grid.get(index))
            .is_some_and(|previous| return !same_row_content(previous, row));
        row.dirty = changed || marked.get(index).copied().unwrap_or_default();

        if changed && *dirty == DirtyState::Clean {
            *dirty = DirtyState::Partial;
        }
    }

    return Ok(grid);
}

fn same_row_content(left: &RowState, right: &RowState) -> bool {
    return left.soft_wrapped == right.soft_wrapped
        && left.wrap_continuation == right.wrap_continuation
        && left.cells == right.cells;
}

fn reset_render_dirty(render: sys::GhosttyRenderState) -> Result<()> {
    let clean = sys::GhosttyRenderStateDirty_GHOSTTY_RENDER_STATE_DIRTY_FALSE;

    return check("reset render dirty state", unsafe {
        sys::ghostty_render_state_set(
            render,
            sys::GhosttyRenderStateOption_GHOSTTY_RENDER_STATE_OPT_DIRTY,
            (&raw const clean).cast::<c_void>(),
        )
    });
}

struct RenderStateHandle(sys::GhosttyRenderState);

impl RenderStateHandle {
    fn new() -> Result<Self> {
        let mut render = ptr::null_mut();
        check("create render state", unsafe {
            sys::ghostty_render_state_new(ptr::null(), &raw mut render)
        })?;

        return Ok(Self(render));
    }
}

impl Drop for RenderStateHandle {
    fn drop(&mut self) {
        unsafe { sys::ghostty_render_state_free(self.0) };
    }
}

pub(super) struct RenderIterators {
    row: sys::GhosttyRenderStateRowIterator,
    cells: sys::GhosttyRenderStateRowCells,
}

impl RenderIterators {
    pub(super) fn new() -> Result<Self> {
        let mut row = ptr::null_mut();
        check("create row iterator", unsafe {
            sys::ghostty_render_state_row_iterator_new(ptr::null(), &raw mut row)
        })?;

        let mut cells = ptr::null_mut();
        if let Err(error) = check("create row cells", unsafe {
            sys::ghostty_render_state_row_cells_new(ptr::null(), &raw mut cells)
        }) {
            unsafe { sys::ghostty_render_state_row_iterator_free(row) };

            return Err(error);
        }
        return Ok(Self { row, cells });
    }

    fn populate(&mut self, render: sys::GhosttyRenderState) -> Result<()> {
        return check("populate row iterator", unsafe {
            sys::ghostty_render_state_get(
                render,
                sys::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&raw mut self.row).cast::<c_void>(),
            )
        });
    }

    fn row_marks(&mut self) -> Result<Vec<bool>> {
        let mut marks = Vec::new();
        while unsafe { sys::ghostty_render_state_row_iterator_next(self.row) } {
            marks.push(row_get(
                self.row,
                "get row dirty state",
                sys::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
            )?);
        }

        return Ok(marks);
    }

    fn all_rows(&mut self, cols: u16) -> Result<Vec<RowState>> {
        let mut grid = Vec::new();
        while unsafe { sys::ghostty_render_state_row_iterator_next(self.row) } {
            let row = u16::try_from(grid.len()).unwrap_or(u16::MAX);
            grid.push(self.read_row(row, cols)?);
        }

        return Ok(grid);
    }

    fn read_row(&mut self, row: u16, cols: u16) -> Result<RowState> {
        let iterator = self.row;
        let mut dirty = false;
        let mut raw_row: sys::GhosttyRow = Default::default();
        get_multi(
            [
                (
                    sys::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                    (&raw mut dirty).cast::<c_void>(),
                    "get row dirty state",
                ),
                (
                    sys::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_RAW,
                    (&raw mut raw_row).cast::<c_void>(),
                    "get raw row",
                ),
                (
                    sys::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                    (&raw mut self.cells).cast::<c_void>(),
                    "populate row cells",
                ),
            ],
            |count, keys, values, written| {
                return unsafe {
                    sys::ghostty_render_state_row_get_multi(iterator, count, keys, values, written)
                };
            },
        )?;

        let mut soft_wrapped = false;
        let mut wrap_continuation = false;
        get_multi(
            [
                (
                    sys::GhosttyRowData_GHOSTTY_ROW_DATA_WRAP,
                    (&raw mut soft_wrapped).cast::<c_void>(),
                    "get row wrap",
                ),
                (
                    sys::GhosttyRowData_GHOSTTY_ROW_DATA_WRAP_CONTINUATION,
                    (&raw mut wrap_continuation).cast::<c_void>(),
                    "get row wrap continuation",
                ),
            ],
            |count, keys, values, written| {
                return unsafe {
                    sys::ghostty_row_get_multi(raw_row, count, keys, values, written)
                };
            },
        )?;

        let mut selection = sys::GhosttyRenderStateRowSelection {
            size: size_of::<sys::GhosttyRenderStateRowSelection>(),
            ..Default::default()
        };
        let has_selection = unsafe {
            sys::ghostty_render_state_row_get(
                iterator,
                sys::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                (&raw mut selection).cast::<c_void>(),
            ) == sys::GhosttyResult_GHOSTTY_SUCCESS
        };

        let mut cells = Vec::with_capacity(usize::from(cols));

        for column in 0..cols {
            if !unsafe { sys::ghostty_render_state_row_cells_next(self.cells) } {
                return Err(Error::GhosttyVt {
                    operation: "iterate row cells",
                    result: sys::GhosttyResult_GHOSTTY_NO_VALUE,
                });
            }

            let selected =
                has_selection && column >= selection.start_x && column <= selection.end_x;
            cells.push(read_cell(self.cells, column, selected)?);
        }

        return Ok(RowState {
            row,
            soft_wrapped,
            wrap_continuation,
            dirty,
            cells: cells.into(),
        });
    }
}

impl Drop for RenderIterators {
    fn drop(&mut self) {
        unsafe {
            sys::ghostty_render_state_row_cells_free(self.cells);

            sys::ghostty_render_state_row_iterator_free(self.row);
        }
    }
}

struct Formatter(sys::GhosttyFormatter);

impl Formatter {
    fn new(terminal: sys::GhosttyTerminal) -> Result<Self> {
        let mut formatter = ptr::null_mut();
        check("create terminal formatter", unsafe {
            sys::ghostty_formatter_terminal_new(ptr::null(), &raw mut formatter, terminal)
        })?;

        return Ok(Self(formatter));
    }

    fn set<T>(
        &self,
        operation: &'static str,
        option: sys::GhosttyFormatterOption,
        value: &T,
    ) -> Result<()> {
        return check(operation, unsafe {
            sys::ghostty_formatter_set(self.0, option, ptr::from_ref(value).cast::<c_void>())
        });
    }

    fn output(&self) -> Result<Vec<u8>> {
        let mut length = 0_usize;
        let size_result = unsafe {
            sys::ghostty_formatter_format_buf(self.0, ptr::null_mut(), 0, &raw mut length)
        };

        if size_result == sys::GhosttyResult_GHOSTTY_SUCCESS && length == 0 {
            return Ok(Vec::new());
        }

        if size_result != sys::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            return Err(Error::GhosttyVt {
                operation: "size formatter output",
                result: size_result,
            });
        }

        let mut output = vec![0_u8; length];
        check("format terminal", unsafe {
            sys::ghostty_formatter_format_buf(
                self.0,
                output.as_mut_ptr(),
                output.len(),
                &raw mut length,
            )
        })?;
        output.truncate(length);
        return Ok(output);
    }
}

impl Drop for Formatter {
    fn drop(&mut self) {
        unsafe { sys::ghostty_formatter_free(self.0) };
    }
}

fn row_get<T: Default>(
    row: sys::GhosttyRenderStateRowIterator,
    operation: &'static str,
    key: sys::GhosttyRenderStateRowData,
) -> Result<T> {
    let mut value = T::default();
    check(operation, unsafe {
        sys::ghostty_render_state_row_get(row, key, (&raw mut value).cast::<c_void>())
    })?;
    return Ok(value);
}

fn read_cell(
    cells: sys::GhosttyRenderStateRowCells,
    column: u16,
    selected: bool,
) -> Result<CellState> {
    let mut style = sys::GhosttyStyle::default();
    let mut raw: sys::GhosttyCell = Default::default();
    let mut stack_buffer = [0_u8; 24];
    let mut buffer = sys::GhosttyBuffer {
        ptr: stack_buffer.as_mut_ptr(),
        cap: stack_buffer.len(),
        len: 0,
    };

    // The grapheme comes last, so one too long for the stack buffer still leaves the style and
    // raw cell written.
    let operations = ["get cell style", "get raw cell", "size cell grapheme"];
    let keys = [
        sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
        sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
        sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
    ];

    let mut values = [
        (&raw mut style).cast::<c_void>(),
        (&raw mut raw).cast::<c_void>(),
        (&raw mut buffer).cast::<c_void>(),
    ];

    let mut written = 0_usize;
    let result = unsafe {
        sys::ghostty_render_state_row_cells_get_multi(
            cells,
            keys.len(),
            keys.as_ptr(),
            values.as_mut_ptr(),
            &raw mut written,
        )
    };
    let grapheme = match result {
        sys::GhosttyResult_GHOSTTY_SUCCESS => {
            let bytes = stack_buffer.get(..buffer.len).ok_or(Error::GhosttyVt {
                operation: "size cell grapheme",
                result,
            })?;
            decode_grapheme(bytes)?
        }
        sys::GhosttyResult_GHOSTTY_OUT_OF_SPACE if written == keys.len() - 1 => {
            read_long_grapheme(cells, buffer.len)?
        }
        result => {
            return Err(Error::GhosttyVt {
                operation: operations
                    .get(written)
                    .copied()
                    .unwrap_or("get cell values"),
                result,
            });
        }
    };

    let mut wide: sys::GhosttyCellWide = Default::default();
    let mut content: sys::GhosttyCellContentTag = Default::default();
    get_multi(
        [
            (
                sys::GhosttyCellData_GHOSTTY_CELL_DATA_WIDE,
                (&raw mut wide).cast::<c_void>(),
                "get cell wide kind",
            ),
            (
                sys::GhosttyCellData_GHOSTTY_CELL_DATA_CONTENT_TAG,
                (&raw mut content).cast::<c_void>(),
                "get cell content tag",
            ),
        ],
        |count, keys, values, written| {
            return unsafe { sys::ghostty_cell_get_multi(raw, count, keys, values, written) };
        },
    )?;

    let style = decode_style(style)?;

    // Ghostty resolves a foreground only from a style color, and a background also for a cell
    // that holds only a background color; other cells skip the query that would fail.
    let resolved_foreground = if style.foreground == ColorSpec::None {
        None
    } else {
        optional_cell_color(
            cells,
            sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
        )?
    };

    let background_only = matches!(
        content,
        sys::GhosttyCellContentTag_GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE
            | sys::GhosttyCellContentTag_GHOSTTY_CELL_CONTENT_BG_COLOR_RGB
    );

    let resolved_background = if style.background == ColorSpec::None && !background_only {
        None
    } else {
        optional_cell_color(
            cells,
            sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
        )?
    };

    return Ok(CellState {
        column,
        grapheme,
        wide_kind: decode_wide_kind(wide)?,
        style,
        resolved_foreground,
        resolved_background,
        selected,
    });
}

fn decode_wide_kind(wide: sys::GhosttyCellWide) -> Result<WideKind> {
    match wide {
        sys::GhosttyCellWide_GHOSTTY_CELL_WIDE_NARROW => return Ok(WideKind::Narrow),
        sys::GhosttyCellWide_GHOSTTY_CELL_WIDE_WIDE => return Ok(WideKind::Wide),
        sys::GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_TAIL => return Ok(WideKind::SpacerTail),
        sys::GhosttyCellWide_GHOSTTY_CELL_WIDE_SPACER_HEAD => return Ok(WideKind::SpacerHead),
        result => {
            return Err(Error::GhosttyVt {
                operation: "decode cell wide kind",
                result: result.cast_signed(),
            });
        }
    }
}

fn decode_grapheme(bytes: &[u8]) -> Result<CompactString> {
    let grapheme = str::from_utf8(bytes).map_err(|source| {
        return Error::InvalidUtf8 {
            operation: "decode cell grapheme",
            source,
        };
    })?;

    return Ok(CompactString::new(grapheme));
}

fn read_long_grapheme(cells: sys::GhosttyRenderStateRowCells, len: usize) -> Result<CompactString> {
    let mut bytes = vec![0_u8; len];
    let mut buffer = sys::GhosttyBuffer {
        ptr: bytes.as_mut_ptr(),
        cap: bytes.len(),
        len: 0,
    };
    check("get cell grapheme", unsafe {
        sys::ghostty_render_state_row_cells_get(
            cells,
            sys::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
            (&raw mut buffer).cast::<c_void>(),
        )
    })?;
    bytes.truncate(buffer.len);
    return decode_grapheme(&bytes);
}

fn optional_cell_color(
    cells: sys::GhosttyRenderStateRowCells,
    key: sys::GhosttyRenderStateRowCellsData,
) -> Result<Option<Rgb>> {
    let mut color = sys::GhosttyColorRgb::default();
    let result = unsafe {
        sys::ghostty_render_state_row_cells_get(cells, key, (&raw mut color).cast::<c_void>())
    };

    match result {
        sys::GhosttyResult_GHOSTTY_SUCCESS => return Ok(Some(color.into())),
        sys::GhosttyResult_GHOSTTY_NO_VALUE => return Ok(None),
        result => {
            return Err(Error::GhosttyVt {
                operation: "get cell color",
                result,
            });
        }
    }
}

fn decode_style(style: sys::GhosttyStyle) -> Result<CellStyle> {
    let has_flag = |flag: sys::GhosttyStyleFlags| return style.flags & flag != 0;
    return Ok(CellStyle {
        foreground: decode_color(style.fg_color)?,
        background: decode_color(style.bg_color)?,
        underline_color: decode_color(style.underline_color)?,
        bold: has_flag(GHOSTTY_STYLE_FLAG_BOLD),
        italic: has_flag(GHOSTTY_STYLE_FLAG_ITALIC),
        faint: has_flag(GHOSTTY_STYLE_FLAG_FAINT),
        blink: has_flag(GHOSTTY_STYLE_FLAG_BLINK),
        inverse: has_flag(GHOSTTY_STYLE_FLAG_INVERSE),
        invisible: has_flag(GHOSTTY_STYLE_FLAG_INVISIBLE),
        strikethrough: has_flag(GHOSTTY_STYLE_FLAG_STRIKETHROUGH),
        overline: has_flag(GHOSTTY_STYLE_FLAG_OVERLINE),
        underline: i32::from(
            (style.flags & GHOSTTY_STYLE_UNDERLINE_MASK) >> GHOSTTY_STYLE_UNDERLINE_SHIFT,
        ),
    });
}

fn decode_color(color: sys::GhosttyStyleColor) -> Result<ColorSpec> {
    match u32::from(color.tag) {
        sys::GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_NONE => return Ok(ColorSpec::None),
        sys::GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_PALETTE => {
            return Ok(ColorSpec::Palette(unsafe { color.value.palette }));
        }
        sys::GhosttyStyleColorTag_GHOSTTY_STYLE_COLOR_RGB => {
            return Ok(ColorSpec::Rgb(unsafe { color.value.rgb }.into()));
        }
        tag => {
            return Err(Error::GhosttyVt {
                operation: "decode style color",
                result: tag.cast_signed(),
            });
        }
    }
}

fn decode_cursor_style(style: sys::GhosttyCursorStyle) -> Result<CursorStyle> {
    match style {
        sys::GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BAR => return Ok(CursorStyle::Bar),
        sys::GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BLOCK => return Ok(CursorStyle::Block),
        sys::GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_UNDERLINE => {
            return Ok(CursorStyle::Underline);
        }
        sys::GhosttyCursorStyle_GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => {
            return Ok(CursorStyle::HollowBlock);
        }
        result => {
            return Err(Error::GhosttyVt {
                operation: "decode cursor style",
                result: result.cast_signed(),
            });
        }
    }
}

fn invalid_snapshot(operation: &'static str) -> Error {
    return Error::GhosttyVt {
        operation,
        result: sys::GhosttyResult_GHOSTTY_INVALID_VALUE,
    };
}

fn semantic_content_eq(left: &SemanticState, right: &SemanticState) -> bool {
    return left.cols == right.cols
        && left.rows == right.rows
        && left.cursor == right.cursor
        && left.modes == right.modes
        && left.colors == right.colors
        && left.active_style == right.active_style
        && left.metadata == right.metadata
        && left.grid.len() == right.grid.len()
        && left.grid.iter().zip(&right.grid).all(|(left, right)| {
            return left.row == right.row
                && left.soft_wrapped == right.soft_wrapped
                && left.wrap_continuation == right.wrap_continuation
                && left.cells == right.cells;
        });
}

impl From<sys::GhosttyColorRgb> for Rgb {
    fn from(color: sys::GhosttyColorRgb) -> Self {
        return Self {
            r: color.r,
            g: color.g,
            b: color.b,
        };
    }
}

pub(super) fn terminal_mode(
    terminal: sys::GhosttyTerminal,
    value: u16,
    ansi: bool,
) -> Result<bool> {
    let mut mode = sys::GhosttyTerminalModeConfig {
        mode: mode_key(value, ansi),
        value: false,
    };
    check("get terminal mode", unsafe {
        sys::ghostty_terminal_get(
            terminal,
            sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MODE,
            (&raw mut mode).cast::<c_void>(),
        )
    })?;
    return Ok(mode.value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ghostty_vt::terminal::GhosttyVt;
    use std::sync::Arc;

    #[test]
    fn captures_unicode_truecolor_cursor_modes_and_alternate_screen() {
        let mut terminal = GhosttyVt::new(12, 4, 100).expect("create terminal");
        terminal.write(b"plain \x1b[38;2;1;2;3m");
        terminal.write("界e\u{301}".as_bytes());
        terminal.write(b"\x1b[0m\x1b[2;3H\x1b[?2004h");
        let primary = terminal.snapshot().expect("primary snapshot");

        assert_eq!(primary.cols, 12);
        assert_eq!(primary.rows, 4);
        assert!(primary.modes.bracketed_paste);
        assert_eq!(primary.cursor.column, Some(2));
        assert_eq!(primary.cursor.row, Some(1));
        assert!(primary.grid[0]
            .cells
            .iter()
            .any(|cell| return cell.grapheme == "界"));
        assert!(primary.grid[0]
            .cells
            .iter()
            .any(|cell| return cell.grapheme == "e\u{301}"));
        assert!(primary.grid[0].cells.iter().any(|cell| {
            return cell.resolved_foreground == Some(Rgb { r: 1, g: 2, b: 3 });
        }));

        terminal.write(b"\x1b[?1049hALT");
        let alternate = terminal.snapshot().expect("alternate snapshot");
        assert!(alternate.modes.alternate_screen);
        assert!(alternate
            .grid
            .iter()
            .flat_map(|row| return row.cells.iter())
            .any(|cell| return cell.grapheme == "A"));

        terminal.write(b"\x1b[?1049l");
        let restored = terminal.snapshot().expect("restored snapshot");
        assert!(!restored.modes.alternate_screen);
        assert_eq!(restored.grid[0].cells[0].grapheme, "p");
        assert!(
            String::from_utf8(terminal.format(Format::Plain).expect("plain format"))
                .expect("plain UTF-8")
                .contains("plain")
        );
        assert!(
            String::from_utf8(terminal.format(Format::Html).expect("HTML format"))
                .expect("HTML UTF-8")
                .contains("plain")
        );
        assert!(terminal
            .format(Format::Vt)
            .expect("VT format")
            .contains(&0x1b));
    }

    #[test]
    fn snapshots_follow_default_color_changes_on_a_clean_screen() {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("create terminal");
        terminal.write(b"text");
        let before = terminal.snapshot().expect("first snapshot");
        terminal.write(b"\x1b]10;rgb:11/22/33\x07\x1b]11;rgb:44/55/66\x07\x1b]12;rgb:77/88/99\x07");
        let changed = terminal
            .snapshot_if_changed()
            .expect("color snapshot")
            .expect("default colors changed");
        assert_eq!(
            changed.colors.foreground,
            Rgb {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
        assert_eq!(
            changed.colors.background,
            Rgb {
                r: 0x44,
                g: 0x55,
                b: 0x66
            }
        );
        assert_eq!(
            changed.colors.cursor,
            Some(Rgb {
                r: 0x77,
                g: 0x88,
                b: 0x99
            })
        );
        assert_eq!(changed.colors.palette, before.colors.palette);
        assert!(changed
            .grid
            .iter()
            .map(|row| return &row.cells)
            .eq(before.grid.iter().map(|row| return &row.cells)));

        terminal.write(b"\x1b]4;1;rgb:aa/bb/cc\x07");
        let palette = terminal.snapshot().expect("palette snapshot");
        assert_eq!(
            palette.colors.palette[1],
            Rgb {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc
            }
        );
    }

    #[test]
    fn snapshots_follow_a_joiner_that_extends_the_previous_cell() {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("create terminal");
        terminal.write("a\u{1f468}".as_bytes());
        terminal.snapshot().expect("snapshot before the joiner");
        terminal.write("\u{200d}".as_bytes());
        let joined = terminal.snapshot().expect("snapshot after the joiner");
        let mut fresh = GhosttyVt::new(8, 2, 0).expect("create terminal");
        fresh.write("a\u{1f468}\u{200d}".as_bytes());
        let expected = fresh.snapshot().expect("fresh snapshot");
        assert_eq!(joined.grid[0].cells, expected.grid[0].cells);
    }

    #[test]
    fn snapshots_follow_a_combining_mark_with_grapheme_clustering_on() {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("create terminal");
        terminal.write(b"\x1b[?2027hae");
        terminal.snapshot().expect("snapshot before the mark");
        terminal.write("\u{301}".as_bytes());
        let combined = terminal.snapshot().expect("snapshot after the mark");

        assert_eq!(combined.grid[0].cells[1].grapheme, "e\u{301}");
    }

    #[test]
    fn tracks_synchronized_output_and_resize() {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("create terminal");
        terminal.write(b"\x1b[?2026hhidden");
        assert!(
            terminal
                .snapshot()
                .expect("sync snapshot")
                .modes
                .synchronized_output
        );

        terminal.write(b"\x1b[?2026l");
        assert!(
            !terminal
                .snapshot()
                .expect("presented snapshot")
                .modes
                .synchronized_output
        );

        terminal.resize(10, 3, 9, 18).expect("resize");
        let resized = terminal.snapshot().expect("resized snapshot");
        assert_eq!((resized.cols, resized.rows), (10, 3));
    }

    #[test]
    fn snapshots_isolate_returned_edits_and_later_terminal_changes() {
        let mut terminal = GhosttyVt::new(4, 2, 0).expect("create terminal");
        terminal.write(b"ab");
        let mut edited = terminal.snapshot().expect("first snapshot");
        Arc::make_mut(&mut edited.grid[0].cells)[0].grapheme = "x".into();

        let original = terminal.snapshot().expect("unchanged terminal snapshot");

        assert_eq!(original.grid[0].cells[0].grapheme, "a");
        assert_eq!(original.grid[0].cells[1].grapheme, "b");

        terminal.write(b"\x1b[Hc\x1b[?2004h");
        let updated = terminal.snapshot().expect("updated snapshot");

        assert_eq!(updated.grid[0].cells[0].grapheme, "c");
        assert!(updated.modes.bracketed_paste);
        assert_eq!(original.grid[0].cells[0].grapheme, "a");
        assert!(!original.modes.bracketed_paste);
        assert_eq!(edited.grid[0].cells[0].grapheme, "x");

        terminal.resize(2, 1, 9, 18).expect("resize terminal");
        let resized = terminal.snapshot().expect("resized snapshot");
        assert_eq!((resized.cols, resized.rows), (2, 1));
        assert_eq!((original.cols, original.rows), (4, 2));
        assert_eq!(original.grid[0].cells.len(), 4);
    }

    #[test]
    fn preserves_native_wrap_and_wide_facts_across_clean_reuse() {
        let mut terminal = GhosttyVt::new(4, 3, 0).expect("create terminal");
        terminal.write("abc界".as_bytes());
        let first = terminal.snapshot().expect("first snapshot");
        assert!(first.grid.iter().any(|row| return row.soft_wrapped));
        assert!(first.grid.iter().any(|row| return row.wrap_continuation));
        assert!(first
            .grid
            .iter()
            .flat_map(|row| return row.cells.iter())
            .any(|cell| {
                return cell.wide_kind == WideKind::Wide;
            }));
        assert!(first
            .grid
            .iter()
            .flat_map(|row| return row.cells.iter())
            .any(|cell| {
                return cell.wide_kind == WideKind::SpacerTail;
            }));
        assert!(first
            .grid
            .iter()
            .flat_map(|row| return row.cells.iter())
            .any(|cell| {
                return cell.wide_kind == WideKind::SpacerHead;
            }));

        let reused = terminal.snapshot().expect("clean reused snapshot");
        assert!(reused.grid.iter().all(|row| return !row.dirty));
        assert!(first.grid.iter().zip(&reused.grid).all(|(left, right)| {
            return left.soft_wrapped == right.soft_wrapped
                && left.wrap_continuation == right.wrap_continuation
                && left.cells == right.cells;
        }));
    }

    #[test]
    fn rejects_unknown_native_wide_kind() {
        assert!(matches!(
            decode_wide_kind(sys::GhosttyCellWide_GHOSTTY_CELL_WIDE_MAX_VALUE),
            Err(Error::GhosttyVt {
                operation: "decode cell wide kind",
                ..
            })
        ));
    }

    #[test]
    fn captures_graphemes_across_stack_and_heap_thresholds_and_tracks_modes() {
        let mut terminal = GhosttyVt::new(10, 2, 0).expect("create terminal");
        let multi_combining = "e\u{300}\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308}";
        terminal.write(format!("a界{multi_combining}").as_bytes());
        let snapshot = terminal.snapshot().expect("snapshot");
        assert!(snapshot.grid[0]
            .cells
            .iter()
            .any(|cell| return cell.grapheme == "a"));
        assert!(snapshot.grid[0]
            .cells
            .iter()
            .any(|cell| return cell.grapheme == "界"));
        assert!(snapshot.grid[0]
            .cells
            .iter()
            .any(|cell| return cell.grapheme == multi_combining));

        let unchanged = terminal.snapshot_if_changed().expect("snapshot_if_changed");
        assert!(unchanged.is_none());

        terminal.write(b"\x1b[?2004h");
        let changed = terminal
            .snapshot_if_changed()
            .expect("bracketed paste enabled");
        assert!(changed.expect("changed state").modes.bracketed_paste);

        let unchanged2 = terminal.snapshot_if_changed().expect("snapshot_if_changed");
        assert!(unchanged2.is_none());

        terminal.write(b"\x1b[?2004l");
        let changed2 = terminal
            .snapshot_if_changed()
            .expect("bracketed paste disabled");
        assert!(!changed2.expect("changed state 2").modes.bracketed_paste);
    }

    #[test]
    fn incremental_snapshot_clears_wrap_continuation_when_predecessor_is_erased() {
        let run = |snapshot_each: bool| {
            let mut terminal = GhosttyVt::new(4, 5, 100_000).expect("create terminal");

            for op in [b"abcd".as_slice(), b" ".as_slice(), b"\x1b[H", b"\x1b[K"] {
                terminal.write(op);

                if snapshot_each {
                    let _snapshot = terminal.snapshot().expect("snapshot");
                }
            }

            let state = terminal.snapshot().expect("final snapshot");
            let first = state.grid.first().expect("first row");
            let second = state.grid.get(1).expect("second row");
            return (first.soft_wrapped, second.wrap_continuation);
        };
        assert_eq!(run(true), run(false));
        assert_eq!(run(false), (false, false));
    }
}
