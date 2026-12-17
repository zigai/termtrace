use super::{
    action, actor_boundaries, admitted_postcondition, control_error_code, control_error_message,
    control_error_response, control_rejected, deliver_response, is_lowercase_blake3_hex,
    mutation_failure_effect, presented_state_hash, reaction_window, screen_frame_error,
    validate_screen_region, AdmittedAction, CachedTextBaseline, ControlCommand,
    ControlErrorDetails, ControlRequest, ControlResponse, ControlResult, Duration, Error,
    FrameVerdict, InputSequenceExecution, Instant, MutationEffect, PendingInputSequence,
    ResponseSender, Result, ScreenWaiter, SessionActor, WaiterReaction, CONTROL_PROTOCOL_VERSION,
    MAX_SCREEN_WAITERS,
};
use termtrace_model::error::format_error_chain;
use termtrace_model::protocol::control::{is_text_match, typed_text, TextMatchBaseline};

impl SessionActor<'_> {
    pub(in crate::recording) fn handle_control_request(
        &mut self,
        request: ControlRequest,
        response_sender: ResponseSender,
    ) -> Result<()> {
        let read_only = !request.command.is_mutation();

        if request.expected_presented_state_hash.is_some() && read_only {
            let response = control_error_response(
                request.request_id,
                "invalid_observation_guard",
                "presented-state guards are only valid for mutations",
                MutationEffect::NotApplied,
            );

            deliver_response(response_sender, response);
            return Ok(());
        }

        let validated = match request.command.validate() {
            Ok(validated) => validated,
            Err(error) => {
                let response = control_error_response(
                    request.request_id,
                    error.code(),
                    format_error_chain(&error),
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }
        };

        let command_hash = if read_only {
            None
        } else {
            let (hash, prior) = self.mutation_history.lookup(
                request.request_id,
                &request.command,
                request.expected_presented_state_hash.as_deref(),
            )?;
            if let Some(response) = prior {
                deliver_response(response_sender, response);
                return Ok(());
            }

            if let Some(response) = self.pending_outer_resize_retry(&request, &hash) {
                deliver_response(response_sender, response);
                return Ok(());
            }

            if self.mutation_history.is_full() {
                let response = control_error_response(
                    request.request_id,
                    "mutation_limit_reached",
                    "session mutation operation limit has been reached",
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }

            Some(hash)
        };

        let stopping = matches!(request.command, ControlCommand::Stop);
        if !read_only
            && !stopping
            && self
                .pending_input_sequence
                .as_ref()
                .is_some_and(PendingInputSequence::exclusive)
        {
            let response = control_error_response(
                request.request_id,
                "action_busy",
                "an actor-ordered action is still applying input or evaluating its postcondition",
                MutationEffect::NotApplied,
            );

            deliver_response(response_sender, response);
            return Ok(());
        }

        if let ControlCommand::WaitScreen {
            stable_for_ns,
            timeout_ns,
            projection,
            text_baseline,
            ..
        } = &request.command
        {
            if let Err(error) = validate_screen_region(
                projection,
                self.live.presented.cols,
                self.live.presented.rows,
            ) {
                let response = screen_frame_error(
                    request.request_id,
                    &error,
                    presented_state_hash(&self.live)?,
                    &self.event_log,
                    "screen_wait_admission",
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }

            if self.screen_waiters.len() >= MAX_SCREEN_WAITERS {
                let response = control_error_response(
                    request.request_id,
                    "waiter_limit_reached",
                    "session screen waiter limit has been reached",
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }

            self.screen_waiters.push(ScreenWaiter {
                request_id: request.request_id,
                predicate: validated.into_predicate(),
                text_baseline: text_baseline.clone().map(CachedTextBaseline::new),
                stable_for: Duration::from_nanos(*stable_for_ns),
                deadline: Instant::now() + Duration::from_nanos(*timeout_ns),
                matching_state: None,
                reaction: None,
                verdict: FrameVerdict::default(),
                projection: *projection,
                response: response_sender,
            });
            return Ok(());
        }

        if let ControlCommand::CaptureStable {
            stable_for_ns,
            timeout_ns,
            projection,
            reaction,
        } = &request.command
        {
            if let Err(error) = validate_screen_region(
                projection,
                self.live.presented.cols,
                self.live.presented.rows,
            ) {
                let response = screen_frame_error(
                    request.request_id,
                    &error,
                    presented_state_hash(&self.live)?,
                    &self.event_log,
                    "stable_capture_admission",
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }

            if self.screen_waiters.len() >= MAX_SCREEN_WAITERS {
                let response = control_error_response(
                    request.request_id,
                    "waiter_limit_reached",
                    "session screen waiter limit has been reached",
                    MutationEffect::NotApplied,
                );

                deliver_response(response_sender, response);
                return Ok(());
            }

            let now = Instant::now();
            let reaction = match reaction {
                Some(reaction) => Some(WaiterReaction {
                    changed_from: match &reaction.changed_from {
                        Some(hash) => hash.clone(),
                        None => presented_state_hash(&self.live)?,
                    },
                    output_bytes: self.progress.output_bytes,
                    deadline: now + reaction_window(*stable_for_ns, reaction.timeout_ns),
                }),
                None => None,
            };
            self.screen_waiters.push(ScreenWaiter {
                request_id: request.request_id,
                predicate: None,
                text_baseline: None,
                stable_for: Duration::from_nanos(*stable_for_ns),
                deadline: now + Duration::from_nanos(*timeout_ns),
                matching_state: None,
                reaction,
                verdict: FrameVerdict::default(),
                projection: *projection,
                response: response_sender,
            });
            return Ok(());
        }

        if self.pending_input_sequence.is_some() && !read_only && !stopping {
            let response = control_error_response(
                request.request_id,
                "input_sequence_busy",
                "another paced input sequence is still in progress",
                MutationEffect::NotApplied,
            );

            deliver_response(response_sender, response);
            return Ok(());
        }

        let event_start_seq = self.event_log.next_seq();
        let guard = request.expected_presented_state_hash.as_deref();
        let invalid_guard = guard.is_some_and(|hash| return !is_lowercase_blake3_hex(hash));
        let current_state_hash = if (guard.is_some() && !invalid_guard)
            || matches!(request.command, ControlCommand::Act { .. })
        {
            Some(self.fresh_presented_state_hash()?)
        } else {
            None
        };

        let stale = guard
            .zip(current_state_hash.as_deref())
            .is_some_and(|(hash, current)| return !invalid_guard && hash != current);

        if !invalid_guard && !stale {
            if stopping {
                self.interrupt_input_sequence(
                    "action_stopped",
                    "stop preempted the pending action",
                )?;
            }

            let sequence = match &request.command {
                ControlCommand::InputSequence {
                    atoms,
                    pace_ns,
                    include_atom_outcomes,
                } => Some((atoms, *pace_ns, *include_atom_outcomes, None)),
                ControlCommand::Act {
                    atoms,
                    pace_ns,
                    include_atom_outcomes,
                    postcondition,
                    projection,
                    text_baseline,
                } => Some((
                    atoms,
                    *pace_ns,
                    *include_atom_outcomes,
                    Some((postcondition, projection, text_baseline)),
                )),
                _ => None,
            };

            if let Some((atoms, pace_ns, include_atom_outcomes, action)) = sequence {
                let admitted_action = action
                    .map(|(postcondition, projection, text_baseline)| {
                        let postcondition =
                            admitted_postcondition(postcondition, validated.into_predicate())?;

                        let text_baseline = match &postcondition {
                            _ if text_baseline.is_some() => text_baseline.clone(),
                            super::AdmittedPostcondition::Screen { predicate, .. }
                                if is_text_match(predicate.predicate()) =>
                            {
                                Some(TextMatchBaseline {
                                    screen: self.screen_baseline(),
                                    typed: typed_text(atoms),
                                })
                            }
                            _ => None,
                        }
                        .map(CachedTextBaseline::new);

                        validate_screen_region(
                            projection,
                            self.live.presented.cols,
                            self.live.presented.rows,
                        )
                        .map_err(Error::ScreenFrame)?;

                        let baseline_state_hash = current_state_hash.clone().ok_or_else(|| {
                            return Error::terminal(
                                "admit action",
                                "missing presented-state baseline",
                            );
                        })?;

                        return Ok(AdmittedAction {
                            postcondition,
                            projection: *projection,
                            baseline_state_hash,
                            baseline_output_bytes: self.progress.output_bytes,
                            text_baseline,
                        });
                    })
                    .transpose();

                let execution = admitted_action.and_then(|action| {
                    let execution = InputSequenceExecution::new(
                        request.request_id,
                        atoms,
                        pace_ns,
                        include_atom_outcomes,
                    )?;

                    self.mutation_history
                        .reserve_command(request.request_id, &request.command)?;

                    return Ok((execution, action));
                });

                match execution {
                    Ok((execution, action)) => {
                        self.pending_input_sequence = Some(PendingInputSequence {
                            request,
                            response_sender,
                            command_hash: command_hash.ok_or_else(|| {
                                return Error::terminal(
                                    "schedule input sequence",
                                    "missing mutation command hash",
                                );
                            })?,
                            event_start_seq,
                            phase: action::InputSequencePhase::Applying { execution, action },
                        });

                        return Ok(());
                    }
                    Err(error) => {
                        let response = match &error {
                            Error::ScreenFrame(error) => screen_frame_error(
                                request.request_id,
                                error,
                                match current_state_hash {
                                    Some(hash) => hash,
                                    None => self.fresh_presented_state_hash()?,
                                },
                                &self.event_log,
                                "action_admission",
                                MutationEffect::NotApplied,
                            ),
                            _ => control_error_response(
                                request.request_id,
                                control_error_code(&error),
                                control_error_message(&error),
                                MutationEffect::NotApplied,
                            ),
                        };

                        if let Some(command_hash) = command_hash {
                            self.mutation_history.remember(
                                request.request_id,
                                &request.command,
                                command_hash,
                                event_start_seq,
                                self.event_log.next_seq(),
                                self.event_log.current_hash(),
                                response.clone(),
                            )?;
                        }

                        deliver_response(response_sender, response);

                        return match error {
                            Error::ControlRejected { .. } | Error::ScreenFrame(_) => Ok(()),
                            error => Err(error),
                        };
                    }
                }
            }
        }

        if !invalid_guard
            && !stale
            && self.owns_outer_resize()
            && matches!(request.command, ControlCommand::Resize { .. })
        {
            let command_hash = command_hash.ok_or_else(|| {
                return Error::terminal(
                    "schedule outer-terminal resize",
                    "missing mutation command hash",
                );
            })?;

            return self.admit_outer_resize(request, command_hash, response_sender);
        }

        let outcome = if invalid_guard {
            Err(control_rejected(
                "invalid_observation_guard",
                "expected presented-state hash must be 64 lowercase hexadecimal characters",
            ))
        } else if stale {
            Err(Error::ControlRejected {
                code: "stale_observation".to_owned(),
                message: format!(
                    "presented state changed; current state hash is {}",
                    current_state_hash.as_deref().unwrap_or_default()
                ),
            })
        } else if read_only {
            self.execute_control_command(request.request_id, &validated)
        } else {
            self.mutation_history
                .reserve_command(request.request_id, &request.command)
                .and_then(|()| {
                    return self.execute_control_command(request.request_id, &validated);
                })
        };

        let effect = match &outcome {
            Err(error) if !read_only => {
                mutation_failure_effect(error, self.event_log.next_seq() != event_start_seq)
            }
            _ => MutationEffect::NotApplied,
        };

        let (response, failure) = match (outcome, stale) {
            (Err(Error::ControlRejected { code, message }), true) => (
                ControlResponse {
                    version: CONTROL_PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: ControlResult::Error {
                        code,
                        message,
                        effect,
                        details: Some(ControlErrorDetails {
                            current_presented_state_hash: current_state_hash.unwrap_or_default(),
                            boundaries: actor_boundaries(&self.event_log),
                            scope: "actor_processed_presented_output".to_owned(),
                            input_sequence: None,
                            screen_frame: None,
                        }),
                    },
                },
                None,
            ),
            (Ok(data), _) => (
                ControlResponse {
                    version: CONTROL_PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: ControlResult::Ok { data },
                },
                None,
            ),
            (Err(Error::ScreenFrame(error)), _) => {
                let current_state_hash = match current_state_hash {
                    Some(hash) => hash,
                    None => self.fresh_presented_state_hash()?,
                };

                (
                    screen_frame_error(
                        request.request_id,
                        &error,
                        current_state_hash,
                        &self.event_log,
                        "screen_frame_projection",
                        effect,
                    ),
                    None,
                )
            }
            (Err(error), _) => (
                control_error_response(
                    request.request_id,
                    control_error_code(&error),
                    control_error_message(&error),
                    effect,
                ),
                match error {
                    Error::ControlRejected { .. }
                    | Error::GhosttyVt { .. }
                    | Error::InvalidTerminalText { .. } => None,
                    error => Some(error),
                },
            ),
        };

        if let Some(command_hash) = command_hash {
            self.mutation_history.remember(
                request.request_id,
                &request.command,
                command_hash,
                event_start_seq,
                self.event_log.next_seq(),
                self.event_log.current_hash(),
                response.clone(),
            )?;
        }

        if response_sender.send(response).is_err() {
            tracing::warn!(request_id = %request.request_id, "control response receiver disconnected");
        }

        return failure.map_or(Ok(()), Err);
    }
}
