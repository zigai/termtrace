use super::{
    actor_boundaries, apply, apply_resize, control_rejected, encode_focus, find_text_regions,
    finish_with_cleanup, interpolate_cell, mode_hash, mouse_button_name, prepare_bytes,
    prepare_key, prepare_paste, presented_state_hash, supported_geometry_cell_count,
    validate_control_input, ByteString, ControlCommand, ControlPayload, Error, Event,
    EventLogWriter, Fact, FocusEvent, InputDescriptor, InputKind, InputSource, Instant,
    MouseAction, MouseButton, OperationStatus, PointerOperation, ProcessSignal, Result,
    SessionActor, TerminalGeometry, Uuid, ValidatedCommand,
};
use crate::recording::process::host_signal;
use nix::sys::termios::LocalFlags;
use termtrace_model::protocol::control::ScreenBaseline;
use termtrace_process::ProcessGroup;

impl SessionActor<'_> {
    /// The presented screen, and whether the PTY line discipline lets typed input show on it:
    /// it echoes, or the program reads raw input and may echo it itself.
    pub(super) fn screen_baseline(&self) -> ScreenBaseline {
        let echoes_input = self.spawned.master.get_termios().is_none_or(|termios| {
            let modes = LocalFlags::from_bits_truncate(termios.local_flags.bits());
            return modes.contains(LocalFlags::ECHO) || !modes.contains(LocalFlags::ICANON);
        });

        return ScreenBaseline::capture(&self.live.presented, echoes_input);
    }

    pub(super) fn execute_control_command(
        &mut self,
        request_id: Uuid,
        command: &ValidatedCommand<'_>,
    ) -> Result<ControlPayload> {
        if matches!(command.command(), ControlCommand::MatchBaseline) {
            let state_hash = self.fresh_presented_state_hash()?;

            return Ok(ControlPayload::MatchBaseline {
                screen: self.screen_baseline(),
                state_hash: Some(state_hash),
            });
        }

        let command = command.command();
        if matches!(command, ControlCommand::Commit) {
            self.event_log.commit()?;

            return Ok(ControlPayload::Acknowledged {
                boundaries: actor_boundaries(&self.event_log),
            });
        }

        if let Some(outcome) = self.execute_observation_command(request_id, command) {
            return outcome;
        }

        match command {
            ControlCommand::Input {
                data,
                input_kind,
                caller_intent,
            } => {
                validate_control_input(data.as_bytes(), caller_intent.as_deref())?;
                let input = prepare_bytes(data.as_bytes(), *input_kind, &mut self.live)?;
                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    input.input_kind,
                    input.descriptor,
                    Some(input.terminal_modes_hash),
                    input.semantic_input,
                    caller_intent.clone(),
                    &input.data,
                )?;

                return Ok(ControlPayload::InputApplied {
                    operation_id: request_id,
                    input_kind: *input_kind,
                    data: data.clone(),
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::InputSequence { .. } | ControlCommand::Act { .. } => {
                return Err(Error::terminal(
                    "dispatch input sequence",
                    "paced input sequence was not scheduled by the actor",
                ));
            }
            ControlCommand::Key { key, modifiers } => {
                let input = prepare_key(*key, *modifiers, &mut self.live, Error::from)?;
                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    input.input_kind,
                    input.descriptor,
                    Some(input.terminal_modes_hash),
                    input.semantic_input,
                    None,
                    &input.data,
                )?;

                return Ok(ControlPayload::InputApplied {
                    operation_id: request_id,
                    input_kind: InputKind::Keys,
                    data: ByteString::new(input.data.into_owned()),
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Paste { data } => {
                validate_control_input(data.as_bytes(), Some("paste"))?;
                let input = prepare_paste(data.as_bytes(), &mut self.live)?;
                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    input.input_kind,
                    input.descriptor,
                    Some(input.terminal_modes_hash),
                    input.semantic_input,
                    None,
                    &input.data,
                )?;

                return Ok(ControlPayload::InputApplied {
                    operation_id: request_id,
                    input_kind: InputKind::Paste,
                    data: ByteString::new(input.data.into_owned()),
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Focus { focused, strict } => {
                let (modes, terminal_modes_hash) =
                    self.live.terminal_modes("serialize focus modes")?;
                let reporting_enabled = modes
                    .values
                    .iter()
                    .any(|mode| return !mode.ansi && mode.number == 1004 && mode.enabled);

                if !reporting_enabled {
                    if *strict {
                        return Err(control_rejected(
                            "focus_reporting_disabled",
                            "the application has not enabled DEC focus reporting mode 1004",
                        ));
                    }
                    return Ok(ControlPayload::InputNoop {
                        input_kind: InputKind::Focus,
                        reason: "focus_reporting_disabled".to_owned(),
                        terminal_modes_hash,
                        boundaries: actor_boundaries(&self.event_log),
                    });
                }

                let encoded =
                    encode_focus(if *focused { FocusEvent::In } else { FocusEvent::Out })?;
                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    InputKind::Focus,
                    InputDescriptor::Focus {
                        focused: *focused,
                        encoder: "libghostty-focus-encoder-v1".to_owned(),
                        terminal_modes_hash: terminal_modes_hash.clone(),
                    },
                    Some(terminal_modes_hash),
                    Some(if *focused { "focus-in" } else { "focus-out" }.to_owned()),
                    None,
                    encoded.as_bytes(),
                )?;

                return Ok(ControlPayload::InputApplied {
                    operation_id: request_id,
                    input_kind: InputKind::Focus,
                    data: encoded,
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Pointer {
                column,
                row,
                operation,
                strict,
            } => {
                if *column >= self.live.geometry.cols || *row >= self.live.geometry.rows {
                    return Err(control_rejected(
                        "pointer_cell_out_of_bounds",
                        &format!(
                            "pointer cell {column},{row} is outside {}x{} geometry",
                            self.live.geometry.cols, self.live.geometry.rows
                        ),
                    ));
                }

                let (modes, terminal_modes_hash) =
                    self.live.terminal_modes("serialize pointer modes")?;
                let reporting_enabled = modes.values.iter().any(|mode| {
                    return !mode.ansi
                        && matches!(mode.number, 9 | 1000 | 1002 | 1003)
                        && mode.enabled;
                });

                if !reporting_enabled {
                    if *strict {
                        return Err(control_rejected(
                            "pointer_reporting_disabled",
                            "the application has not enabled a DEC mouse tracking mode",
                        ));
                    }
                    return Ok(ControlPayload::InputNoop {
                        input_kind: InputKind::Pointer,
                        reason: "pointer_reporting_disabled".to_owned(),
                        terminal_modes_hash,
                        boundaries: actor_boundaries(&self.event_log),
                    });
                }

                let mut encoded = Vec::new();
                let (operation_name, button_name, lines, end_cell, click_count) = match operation {
                    PointerOperation::Click { button } => {
                        if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown) {
                            return Err(control_rejected(
                                "invalid_pointer_button",
                                "wheel buttons are reserved for scroll operations",
                            ));
                        }

                        for action in [MouseAction::Press, MouseAction::Release] {
                            encoded.extend_from_slice(
                                self.live
                                    .semantic
                                    .encode_mouse(
                                        action,
                                        Some(*button),
                                        *column,
                                        *row,
                                        self.live.geometry.cols,
                                        self.live.geometry.rows,
                                        self.live.geometry.pixel_width,
                                        self.live.geometry.pixel_height,
                                    )?
                                    .as_bytes(),
                            );
                        }

                        ("click", mouse_button_name(*button), 0, None, 1)
                    }
                    PointerOperation::MultiClick { button, count } => {
                        if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown)
                            || !(2..=4).contains(count)
                        {
                            return Err(control_rejected(
                                "invalid_multi_click",
                                "multi-click requires a non-wheel button and a count from 2 through 4",
                            ));
                        }

                        for _ in 0..*count {
                            for action in [MouseAction::Press, MouseAction::Release] {
                                encoded.extend_from_slice(
                                    self.live
                                        .semantic
                                        .encode_mouse(
                                            action,
                                            Some(*button),
                                            *column,
                                            *row,
                                            self.live.geometry.cols,
                                            self.live.geometry.rows,
                                            self.live.geometry.pixel_width,
                                            self.live.geometry.pixel_height,
                                        )?
                                        .as_bytes(),
                                );
                            }
                        }

                        ("multi_click", mouse_button_name(*button), 0, None, *count)
                    }
                    PointerOperation::Move => {
                        encoded.extend_from_slice(
                            self.live
                                .semantic
                                .encode_mouse(
                                    MouseAction::Motion,
                                    None,
                                    *column,
                                    *row,
                                    self.live.geometry.cols,
                                    self.live.geometry.rows,
                                    self.live.geometry.pixel_width,
                                    self.live.geometry.pixel_height,
                                )?
                                .as_bytes(),
                        );

                        ("move", "none", 0, None, 0)
                    }
                    PointerOperation::Drag {
                        button,
                        to_column,
                        to_row,
                        steps,
                    } => {
                        if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown)
                            || *steps == 0
                            || *steps > 100
                            || *to_column >= self.live.geometry.cols
                            || *to_row >= self.live.geometry.rows
                        {
                            return Err(control_rejected(
                                "invalid_pointer_drag",
                                "drag requires a non-wheel button, an in-bounds destination, and 1 through 100 motion steps",
                            ));
                        }

                        encoded.extend_from_slice(
                            self.live
                                .semantic
                                .encode_mouse(
                                    MouseAction::Press,
                                    Some(*button),
                                    *column,
                                    *row,
                                    self.live.geometry.cols,
                                    self.live.geometry.rows,
                                    self.live.geometry.pixel_width,
                                    self.live.geometry.pixel_height,
                                )?
                                .as_bytes(),
                        );

                        let step_count = u32::from(*steps);

                        for step in 1..=step_count {
                            let drag_column =
                                interpolate_cell(*column, *to_column, step, step_count);
                            let drag_row = interpolate_cell(*row, *to_row, step, step_count);
                            encoded.extend_from_slice(
                                self.live
                                    .semantic
                                    .encode_mouse(
                                        MouseAction::Motion,
                                        Some(*button),
                                        drag_column,
                                        drag_row,
                                        self.live.geometry.cols,
                                        self.live.geometry.rows,
                                        self.live.geometry.pixel_width,
                                        self.live.geometry.pixel_height,
                                    )?
                                    .as_bytes(),
                            );
                        }

                        encoded.extend_from_slice(
                            self.live
                                .semantic
                                .encode_mouse(
                                    MouseAction::Release,
                                    Some(*button),
                                    *to_column,
                                    *to_row,
                                    self.live.geometry.cols,
                                    self.live.geometry.rows,
                                    self.live.geometry.pixel_width,
                                    self.live.geometry.pixel_height,
                                )?
                                .as_bytes(),
                        );

                        (
                            "drag",
                            mouse_button_name(*button),
                            0,
                            Some((*to_column, *to_row)),
                            0,
                        )
                    }
                    PointerOperation::Scroll { lines } => {
                        if *lines == 0 || lines.unsigned_abs() > 100 {
                            return Err(control_rejected(
                                "invalid_scroll_lines",
                                "scroll lines must be between -100 and 100 and nonzero",
                            ));
                        }

                        let button =
                            if *lines < 0 { MouseButton::WheelUp } else { MouseButton::WheelDown };

                        for _ in 0..lines.unsigned_abs() {
                            encoded.extend_from_slice(
                                self.live
                                    .semantic
                                    .encode_mouse(
                                        MouseAction::Press,
                                        Some(button),
                                        *column,
                                        *row,
                                        self.live.geometry.cols,
                                        self.live.geometry.rows,
                                        self.live.geometry.pixel_width,
                                        self.live.geometry.pixel_height,
                                    )?
                                    .as_bytes(),
                            );
                        }

                        ("scroll", mouse_button_name(button), *lines, None, 0)
                    }
                };

                if encoded.is_empty() {
                    if *strict {
                        return Err(control_rejected(
                            "pointer_has_no_output",
                            "the current tracking mode suppressed this pointer operation",
                        ));
                    }
                    return Ok(ControlPayload::InputNoop {
                        input_kind: InputKind::Pointer,
                        reason: "pointer_has_no_output".to_owned(),
                        terminal_modes_hash,
                        boundaries: actor_boundaries(&self.event_log),
                    });
                }

                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    InputKind::Pointer,
                    InputDescriptor::Pointer {
                        operation: operation_name.to_owned(),
                        button: button_name.to_owned(),
                        lines,
                        column: *column,
                        row: *row,
                        end_column: end_cell.map(|cell| return cell.0),
                        end_row: end_cell.map(|cell| return cell.1),
                        click_count,
                        cols: self.live.geometry.cols,
                        rows: self.live.geometry.rows,
                        pixel_width: self.live.geometry.pixel_width,
                        pixel_height: self.live.geometry.pixel_height,
                        encoder: "libghostty-mouse-encoder-v1".to_owned(),
                        terminal_modes_hash: terminal_modes_hash.clone(),
                    },
                    Some(terminal_modes_hash),
                    Some(format!("pointer-{operation_name}")),
                    None,
                    &encoded,
                )?;

                return Ok(ControlPayload::InputApplied {
                    operation_id: request_id,
                    input_kind: InputKind::Pointer,
                    data: ByteString::new(encoded),
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Activate {
                text,
                unique,
                strict,
            } => {
                if text.is_empty() || text.len() > 4096 || text.contains('\n') {
                    return Err(control_rejected(
                        "invalid_activation_text",
                        "activation text must contain 1 to 4096 bytes on one row",
                    ));
                }

                if self.live.semantic.synchronized_output()? {
                    return Err(control_rejected(
                        "presentation_transaction_active",
                        "text activation is unavailable during synchronized output",
                    ));
                }

                // Outside synchronized output the refreshed presented state is the VT state.
                self.live.ensure_presented()?;
                let modes = &self.live.presented.modes;
                let state_hash = presented_state_hash(&self.live)?;
                let matches = find_text_regions(&self.live.presented, text);
                let visible = matches
                    .iter()
                    .filter(|region| return !region.concealed)
                    .collect::<Vec<_>>();

                if visible.is_empty() {
                    let code = if matches.is_empty() {
                        "activation_text_not_found"
                    } else {
                        "activation_text_concealed"
                    };
                    return Err(control_rejected(
                        code,
                        "activation requires a visible row-contained text match",
                    ));
                }

                if *unique && visible.len() != 1 {
                    let candidates = visible
                        .iter()
                        .map(|region| {
                            return format!(
                                "{}:{}-{}",
                                region.row, region.start_column, region.end_column
                            );
                        })
                        .collect::<Vec<_>>()
                        .join(",");

                    return Err(control_rejected(
                        "activation_text_ambiguous",
                        &format!("activation text matched multiple regions: {candidates}"),
                    ));
                }

                let region = visible.first().ok_or_else(|| {
                    return control_rejected("activation_text_not_found", "no match");
                })?;

                let target_column = region
                    .start_column
                    .saturating_add(region.end_column.saturating_sub(region.start_column + 1) / 2);

                let terminal_modes_hash = mode_hash(modes, "serialize activation modes")?;

                let reporting_enabled = modes.values.iter().any(|mode| {
                    return !mode.ansi
                        && matches!(mode.number, 9 | 1000 | 1002 | 1003)
                        && mode.enabled;
                });

                if !reporting_enabled {
                    if *strict {
                        return Err(control_rejected(
                            "pointer_reporting_disabled",
                            "the application has not enabled a DEC mouse tracking mode",
                        ));
                    }
                    return Ok(ControlPayload::InputNoop {
                        input_kind: InputKind::Pointer,
                        reason: "pointer_reporting_disabled".to_owned(),
                        terminal_modes_hash,
                        boundaries: actor_boundaries(&self.event_log),
                    });
                }

                let mut encoded = Vec::new();
                for action in [MouseAction::Press, MouseAction::Release] {
                    encoded.extend_from_slice(
                        self.live
                            .semantic
                            .encode_mouse(
                                action,
                                Some(MouseButton::Left),
                                target_column,
                                region.row,
                                self.live.geometry.cols,
                                self.live.geometry.rows,
                                self.live.geometry.pixel_width,
                                self.live.geometry.pixel_height,
                            )?
                            .as_bytes(),
                    );
                }

                if encoded.is_empty() {
                    if *strict {
                        return Err(control_rejected(
                            "pointer_has_no_output",
                            "the current tracking mode suppressed the activation click",
                        ));
                    }
                    return Ok(ControlPayload::InputNoop {
                        input_kind: InputKind::Pointer,
                        reason: "pointer_has_no_output".to_owned(),
                        terminal_modes_hash,
                        boundaries: actor_boundaries(&self.event_log),
                    });
                }

                let applied = apply(
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    request_id,
                    InputSource::Agent,
                    InputKind::Pointer,
                    InputDescriptor::Activate {
                        text: text.clone(),
                        start_column: region.start_column,
                        end_column: region.end_column,
                        row: region.row,
                        target_column,
                        presented_state_hash: state_hash.clone(),
                        cols: self.live.geometry.cols,
                        rows: self.live.geometry.rows,
                        encoder: "libghostty-mouse-encoder-v1".to_owned(),
                        terminal_modes_hash: terminal_modes_hash.clone(),
                    },
                    Some(terminal_modes_hash),
                    Some("activate-visible-text".to_owned()),
                    None,
                    &encoded,
                )?;

                return Ok(ControlPayload::Activated {
                    operation_id: request_id,
                    text: text.clone(),
                    start_column: region.start_column,
                    end_column: region.end_column,
                    row: region.row,
                    target_column,
                    presented_state_hash: state_hash,
                    data: ByteString::new(encoded),
                    bytes_written: applied.bytes_written,
                    intent_event_seq: applied.intent_event_seq,
                    result_event_seq: applied.result_event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Resize {
                cols,
                rows,
                pixel_width,
                pixel_height,
            } => {
                let geometry = TerminalGeometry {
                    cols: *cols,
                    rows: *rows,
                    pixel_width: *pixel_width,
                    pixel_height: *pixel_height,
                };

                validate_control_geometry(geometry)?;

                apply_resize(
                    self.spawned.master.as_mut(),
                    &mut self.event_log,
                    request_id,
                    geometry,
                )?;

                self.live.apply_resize(geometry)?;

                return Ok(ControlPayload::Acknowledged {
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Signal { signal } => {
                apply_signal(
                    self.spawned.pid,
                    &mut self.event_log,
                    request_id,
                    *signal,
                    false,
                )?;

                return Ok(ControlPayload::Acknowledged {
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Application { data } => {
                self.event_log.append(Event::Application {
                    operation_id: request_id,
                    data: data.clone(),
                })?;

                return Ok(ControlPayload::Acknowledged {
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Mark { label } => {
                let label = label.trim();
                let event_seq = self.event_log.append(Event::Marker {
                    operation_id: request_id,
                    label: label.to_owned(),
                })?;

                return Ok(ControlPayload::Marked {
                    label: label.to_owned(),
                    event_seq,
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::Stop => {
                apply_signal(
                    self.spawned.pid,
                    &mut self.event_log,
                    request_id,
                    ProcessSignal::Terminate,
                    true,
                )?;

                self.termination
                    .observe(Fact::SignalForwarded { at: Instant::now() });

                return Ok(ControlPayload::Acknowledged {
                    boundaries: actor_boundaries(&self.event_log),
                });
            }
            ControlCommand::MatchBaseline
            | ControlCommand::Commit
            | ControlCommand::Ping
            | ControlCommand::Status
            | ControlCommand::EventCursor { .. }
            | ControlCommand::Snapshot
            | ControlCommand::ScreenFrame { .. }
            | ControlCommand::WaitScreen { .. }
            | ControlCommand::CaptureStable { .. } => {
                return Err(control_rejected(
                    "invalid_control_dispatch",
                    "observation command reached the mutation dispatcher",
                ));
            }
        }
    }
}

fn validate_control_geometry(geometry: TerminalGeometry) -> Result<()> {
    if supported_geometry_cell_count(geometry.cols, geometry.rows).is_none()
        || geometry.pixel_width == 0
        || geometry.pixel_height == 0
    {
        return Err(control_rejected(
            "invalid_geometry",
            "terminal geometry exceeds the supported row, column, or cell limit, or has zero pixels",
        ));
    }
    return Ok(());
}

pub(in crate::recording) fn apply_signal(
    pid: Option<u32>,
    event_log: &mut EventLogWriter,
    operation_id: Uuid,
    signal: ProcessSignal,
    missing_is_ok: bool,
) -> Result<()> {
    let (signal, name) = host_signal(signal);
    event_log.append(Event::SignalIntent {
        operation_id,
        number: signal as i32,
        name: name.to_owned(),
    })?;

    let signal_result = pid
        .and_then(ProcessGroup::from_leader)
        .ok_or_else(termtrace_process::SignalError::no_such_process)
        .and_then(|group| return group.signal(signal));

    let status = if signal_result.is_ok() {
        OperationStatus::Applied
    } else {
        OperationStatus::Failed
    };

    let result_write: Result<()> = event_log
        .append(Event::SignalResult {
            operation_id,
            status,
            error_code: signal_result
                .as_ref()
                .err()
                .map(|error| format!("os_errno_{}", error.raw_os_error())),
        })
        .map(|_| ())
        .map_err(Error::from);

    let Some(error) = signal_result.err() else {
        return result_write;
    };
    if missing_is_ok && error.is_no_such_process() {
        return result_write;
    }
    return finish_with_cleanup(
        Err(control_rejected(
            "signal_failed",
            &format!("signal child process group failed: {error}"),
        )),
        result_write,
    );
}
