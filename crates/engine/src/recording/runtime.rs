//! Runtime orchestration for one-shot PTY recording.

use super::{
    actor::SessionActor,
    control::{apply_signal, PendingInputSequence, ScreenWaiter},
    inbox::runtime_inbox,
    input::{apply, apply_resize},
    model::{RuntimeMessage, TerminalGeometry},
    outer_resize::{OuterResize, ResizeAuthority},
    presentation::{deliver_query_reply, process_semantic_output, MirrorFilter},
    process::RuntimeWorkers,
    reply_fence::Release,
    support::finish_with_cleanup,
    termination::{Effect, Fact, Tick},
};
use crate::{Error, Result};
use portable_pty::ExitStatus;
use signal_hook::iterator::Signals;
use std::{
    io,
    mem::{replace, take},
    path::PathBuf,
    sync::{mpsc::RecvTimeoutError, Arc},
    thread,
    time::{Duration, Instant},
};
use termtrace_model::execution::session::RecordingFailurePolicy;
use termtrace_model::{
    execution::event::{Event, InputDescriptor, InputKind, InputSource, LifecycleKind},
    execution::session::{ResourceLimitKind, ResourceLimitOutcome},
    protocol::control::{ControlCommand, ControlRequest, ProcessSignal},
};
use uuid::Uuid;

pub(super) struct RuntimeOutcome {
    pub(super) status: ExitStatus,
    pub(super) output_bytes: u64,
    pub(super) resource_limit: Option<ResourceLimitOutcome>,
}

/// Record a command running in a real pseudo-terminal and mirror its output.
///
/// # Errors
///
/// Returns an error when configuration is invalid, secure artifacts cannot be
/// created, PTY setup or child execution fails, output cannot be mirrored, or
pub(super) fn run(
    actor: &mut SessionActor<'_>,
    forward_stdin: bool,
    initial_geometry: TerminalGeometry,
    control_socket: &str,
    host_signals: Signals,
    startup_error: Option<Error>,
    resize_authority: &ResizeAuthority,
) -> Result<RuntimeOutcome> {
    let (sender, output, receiver) = runtime_inbox(64, Arc::clone(&actor.progress.pty_reads));
    let reader = replace(&mut actor.spawned.reader, Box::new(io::empty()));
    let master_fd = actor.spawned.master.as_raw_fd();
    actor.outer_resize = match OuterResize::start(resize_authority, &sender) {
        Ok(outer_resize) => outer_resize,
        Err(error) => {
            return finish_with_cleanup(Err(error), actor.spawned.reap_after_failure());
        }
    };

    let started = RuntimeWorkers::start(
        reader,
        master_fd,
        &sender,
        output,
        receiver,
        forward_stdin,
        initial_geometry,
        control_socket,
        host_signals,
    );
    let (workers, receiver) = match started {
        Ok(started) => started,
        Err(error) => {
            return finish_with_cleanup(Err(error), actor.spawned.reap_after_failure());
        }
    };

    drop(sender);

    let result = (|| {
        if let Some(error) = startup_error {
            return Err(error);
        }

        let started_at = Instant::now();
        let mut last_activity_at = Instant::now();
        let mut control_server_stopped = false;
        // Reap once up front; later exits announce themselves through SIGCHLD.
        let mut child_may_have_exited = true;

        loop {
            let deadline = actor.next_deadline(started_at, last_activity_at);
            let received = receiver.recv(deadline);

            actor.event_log.observe_durable();

            let mut received_output = false;

            match received {
                Ok(RuntimeMessage::ControlServerStopped) => control_server_stopped = true,
                Ok(message) => {
                    received_output = matches!(&message, RuntimeMessage::Output { .. });
                    // SIGCHLD reports every exit; reaping only then avoids a wait per message.
                    child_may_have_exited |= matches!(
                        &message,
                        RuntimeMessage::ChildStateChanged
                            | RuntimeMessage::OutputClosed
                            | RuntimeMessage::ReadFailed(_)
                    );

                    if matches!(
                        &message,
                        RuntimeMessage::Output { .. }
                            | RuntimeMessage::Input(_)
                            | RuntimeMessage::Control { .. }
                            | RuntimeMessage::Resize(_)
                    ) {
                        last_activity_at = Instant::now();
                    }

                    actor.process_runtime_message(message)?;
                }
                Err(RecvTimeoutError::Disconnected) if !actor.termination.output_closed() => {
                    return Err(Error::terminal(
                        "receive runtime event",
                        "PTY reader disconnected before reporting closure",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // A closed inbox returns at once, so wait out the deadline here instead.
                    let Some(deadline) = deadline else {
                        return Err(Error::terminal(
                            "receive runtime event",
                            "runtime inbox closed with no pending deadline",
                        ));
                    };
                    thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    child_may_have_exited = true;
                }
                Err(RecvTimeoutError::Timeout) => child_may_have_exited = true,
            }

            if !actor.termination.child_exited()
                && replace(&mut child_may_have_exited, false)
                && let Some(status) = actor
                    .spawned
                    .child
                    .try_wait()
                    .map_err(|error| return Error::terminal_failed("poll child", error))?
            {
                actor.termination.observe(Fact::ChildExited {
                    status,
                    at: Instant::now(),
                });
            }

            let child_exited = actor.termination.child_exited();
            let output_closed = actor.termination.output_closed();
            let output_burst = actor.progress.output_pending();
            actor.advance_input_sequence(child_exited, output_closed, output_burst)?;
            actor.expire_outer_resize(false)?;
            let expired = actor.live.reply_fence.expire(Instant::now());
            actor.release(expired)?;
            actor.event_log.flush_due()?;
            actor.evaluate_screen_waiters(child_exited, output_closed)?;
            actor.enforce_resource_limits(started_at, last_activity_at)?;
            let effects = actor.termination.step(Tick {
                now: Instant::now(),
                received_output,
                output_bytes: actor.progress.output_bytes,
                input_pending: actor.pending_input_sequence.is_some()
                    || actor.live.reply_fence.waiting(),
            });

            let mut control_shutdown_finished = false;
            for effect in effects {
                match effect {
                    Effect::AppendHostError { code, message } => {
                        actor.event_log.append(Event::HostError {
                            code: code.to_owned(),
                            message: message.to_owned(),
                        })?;
                    }
                    Effect::KillProcessGroup => actor.spawned.kill_process_group(),
                    Effect::Fail { operation, reason } => {
                        return Err(Error::terminal(operation, reason));
                    }
                    Effect::BeginControlShutdown => workers.begin_control_shutdown()?,
                    Effect::AwaitControlShutdown => {
                        control_shutdown_finished = control_server_stopped;
                    }
                }
            }

            if control_shutdown_finished {
                break;
            }
        }

        actor.live.ensure_presented()?;
        actor.evaluate_screen_waiters(true, actor.termination.output_closed())?;
        actor.fail_screen_waiters(
            "child_completed",
            "child completed before screen predicate matched",
        );
        actor.expire_outer_resize(true)?;
        return actor
            .termination
            .exit_status()
            .cloned()
            .ok_or_else(|| return Error::terminal("wait for child", "missing exit status"));
    })();
    let result = match result {
        Err(error) if actor.failure_policy == RecordingFailurePolicy::Preserve => {
            super::degraded::preserve_terminal(actor, &receiver, &error);

            Err(error)
        }
        Err(error) => finish_with_cleanup(Err(error), actor.spawned.reap_after_failure()),
        Ok(status) => Ok(status),
    };

    let status = workers.finish(receiver, result)?;

    actor.live.ensure_presented()?;

    return Ok(RuntimeOutcome {
        status,
        output_bytes: actor.progress.output_bytes,
        resource_limit: actor.progress.resource_limit.clone(),
    });
}

impl SessionActor<'_> {
    fn forward_host_signal(
        &mut self,
        signal: ProcessSignal,
        code: &str,
        message: &str,
    ) -> Result<()> {
        self.termination
            .observe(Fact::SignalForwarded { at: Instant::now() });

        self.event_log.append(Event::HostError {
            code: code.to_owned(),
            message: message.to_owned(),
        })?;

        let operation_id = Uuid::now_v7();
        self.mutation_history.reserve_operation(operation_id)?;

        return apply_signal(
            self.spawned.pid,
            &mut self.event_log,
            operation_id,
            signal,
            true,
        );
    }

    /// Earliest instant at which the runtime loop must act without a new message.
    fn next_deadline(&self, started_at: Instant, last_activity_at: Instant) -> Option<Instant> {
        let limits = self
            .progress
            .resource_limit
            .is_none()
            .then(|| {
                return [
                    self.resource_limits.max_duration_ms.and_then(|limit| {
                        return started_at.checked_add(Duration::from_millis(limit));
                    }),
                    self.resource_limits.idle_timeout_ms.and_then(|limit| {
                        return last_activity_at.checked_add(Duration::from_millis(limit));
                    }),
                ];
            })
            .into_iter()
            .flatten()
            .flatten();

        return [
            self.pending_input_sequence
                .as_ref()
                .map(PendingInputSequence::next_deadline),
            self.termination.next_deadline(),
            self.event_log.flush_deadline(),
            self.outer_resize_deadline(),
            self.live.reply_fence.deadline(),
        ]
        .into_iter()
        .flatten()
        .chain(self.screen_waiters.iter().map(ScreenWaiter::next_deadline))
        .chain(limits)
        .min();
    }

    fn enforce_resource_limits(
        &mut self,
        started_at: Instant,
        last_activity_at: Instant,
    ) -> Result<()> {
        if self.progress.resource_limit.is_some() {
            return Ok(());
        }

        let detected = (|| {
            if let Some(limit) = self.resource_limits.output_bytes
                && self.progress.output_bytes > limit
            {
                return Some((
                    ResourceLimitOutcome {
                        kind: ResourceLimitKind::OutputBytes,
                        limit,
                        observed: self.progress.output_bytes,
                    },
                    "output_budget_exceeded",
                    format!(
                        "output budget of {limit} bytes was exceeded at {} observed bytes; every observed byte was retained",
                        self.progress.output_bytes
                    ),
                ));
            }

            if let Some(limit_ms) = self.resource_limits.max_duration_ms {
                let elapsed_ms =
                    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

                if elapsed_ms >= limit_ms {
                    return Some((
                        ResourceLimitOutcome {
                            kind: ResourceLimitKind::MaxDuration,
                            limit: limit_ms,
                            observed: elapsed_ms,
                        },
                        "max_duration_exceeded",
                        format!(
                            "session duration limit of {limit_ms}ms was exceeded at {elapsed_ms}ms; terminating process group"
                        ),
                    ));
                }
            }

            if let Some(limit_ms) = self.resource_limits.idle_timeout_ms {
                let idle_ms =
                    u64::try_from(last_activity_at.elapsed().as_millis()).unwrap_or(u64::MAX);

                if idle_ms >= limit_ms {
                    return Some((
                        ResourceLimitOutcome {
                            kind: ResourceLimitKind::IdleTimeout,
                            limit: limit_ms,
                            observed: idle_ms,
                        },
                        "idle_timeout_exceeded",
                        format!(
                            "idle timeout of {limit_ms}ms without activity was exceeded at {idle_ms}ms; terminating process group"
                        ),
                    ));
                }
            }

            return None;
        })();
        let Some((outcome, code, message)) = detected else {
            return Ok(());
        };
        self.event_log.append(Event::HostError {
            code: code.to_owned(),
            message,
        })?;

        let operation_id = Uuid::now_v7();
        self.mutation_history.reserve_operation(operation_id)?;
        apply_signal(
            self.spawned.pid,
            &mut self.event_log,
            operation_id,
            ProcessSignal::Terminate,
            true,
        )?;

        self.termination.observe(Fact::ResourceLimitExceeded {
            kind: outcome.kind,
            limit: outcome.limit,
            at: Instant::now(),
        });

        self.progress.resource_limit = Some(outcome);
        return Ok(());
    }

    fn mirror_bytes(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }

        if self.progress.mirror_open
            && let Err(source) = self
                .output
                .write_all(data)
                .and_then(|()| return self.output.flush())
        {
            if !self.continue_after_output_mirror_closes {
                return Err(Error::Filesystem {
                    path: PathBuf::from("<stdout>"),
                    source,
                });
            }

            self.progress.mirror_open = false;
            self.live.answers_queries = true;
            self.live.mirror_filter = MirrorFilter::Raw;
            self.event_log.append(Event::HostError {
                code: "output_mirror_closed".to_owned(),
                message: format!(
                    "presentation output closed while canonical PTY recording continued: {source}"
                ),
            })?;
            let held = self.live.reply_fence.abandon();
            self.release(held)?;
        }

        return Ok(());
    }

    fn release(&mut self, releases: Vec<Release>) -> Result<()> {
        for release in releases {
            match release {
                Release::Input(data) => {
                    let operation_id = Uuid::now_v7();
                    self.mutation_history.reserve_operation(operation_id)?;
                    apply(
                        self.spawned.writer.as_mut(),
                        &mut self.event_log,
                        operation_id,
                        InputSource::Human,
                        InputKind::Raw,
                        InputDescriptor::Raw,
                        None,
                        Some("raw".to_owned()),
                        None,
                        &data,
                    )?;
                }
                // A child that closed its terminal can no longer read a reply.
                Release::Reply(_) if self.termination.output_closed() => {}
                Release::Reply(reply) => {
                    deliver_query_reply(self.spawned.writer.as_mut(), &mut self.event_log, reply)?;
                }
            }
        }

        return Ok(());
    }

    fn process_runtime_message(&mut self, message: RuntimeMessage) -> Result<()> {
        match message {
            RuntimeMessage::Output { data, observed } => {
                self.progress.applied_pty_reads = self.progress.applied_pty_reads.saturating_add(1);

                // Establish canonical causality before any fallible mirror, parser, or reply.
                let source_event_seq = match self
                    .event_log
                    .append_observed_output_bytes(&data, Some(observed))
                {
                    Ok(sequence) => sequence,
                    Err(error) => {
                        self.progress.unrecorded_output = data;

                        return Err(error.into());
                    }
                };
                self.live.source_event_seq = Some(source_event_seq);
                self.progress.output_bytes = self
                    .progress
                    .output_bytes
                    .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));

                process_semantic_output(
                    &mut self.live,
                    self.spawned.writer.as_mut(),
                    &mut self.event_log,
                    &data,
                )?;
                let mirrored = if self.live.mirror_filter != MirrorFilter::Raw {
                    take(&mut self.live.mirror_output)
                } else {
                    data
                };
                self.mirror_bytes(&mirrored)?;
            }
            RuntimeMessage::OutputClosed => {
                self.live.ensure_presented()?;
                self.live.close_output();
                if self.live.mirror_filter != MirrorFilter::Raw {
                    let mirrored = take(&mut self.live.mirror_output);
                    self.mirror_bytes(&mirrored)?;
                }

                self.termination.observe(Fact::OutputClosed);
                self.event_log.append(Event::Lifecycle {
                    lifecycle_kind: LifecycleKind::OutputClosed,
                    pid: self.spawned.pid,
                })?;
            }
            RuntimeMessage::ReadFailed(reason) => {
                return Err(Error::terminal("read PTY output", reason));
            }
            RuntimeMessage::Input(data) => {
                let releases = self.live.reply_fence.filter_input(data);
                self.release(releases)?;
            }
            RuntimeMessage::InputFailed(reason) => {
                return Err(Error::terminal("read standard input", reason));
            }
            RuntimeMessage::Resize(geometry) if self.owns_outer_resize() => {
                self.observe_outer_grid(geometry)?;
            }
            RuntimeMessage::OuterResizeReply {
                request_id,
                dispatch,
            } => {
                self.handle_outer_resize_reply(request_id, dispatch)?;
            }
            RuntimeMessage::Resize(geometry) => {
                let operation_id = Uuid::now_v7();
                self.mutation_history.reserve_operation(operation_id)?;
                apply_resize(
                    self.spawned.master.as_mut(),
                    &mut self.event_log,
                    operation_id,
                    geometry,
                )?;

                self.live.apply_resize(geometry)?;
            }
            RuntimeMessage::ResizeFailed(reason) => {
                return Err(Error::terminal("read terminal geometry", reason));
            }
            RuntimeMessage::HostSignal(signal) => {
                self.forward_host_signal(
                    signal,
                    "recorder_signal_received",
                    &format!(
                        "recorder received {signal:?}; forwarding it to the child process group"
                    ),
                )?;
            }
            RuntimeMessage::TerminalInputClosed => {
                self.live.answers_queries = true;
                let held = self.live.reply_fence.abandon();
                self.release(held)?;
                self.forward_host_signal(
                    ProcessSignal::Hangup,
                    "terminal_input_closed",
                    "attached terminal input closed; sending hangup to the child process group",
                )?;
            }
            RuntimeMessage::Control { request, response } => {
                if inspects_presented_screen(&request) {
                    self.live.ensure_presented()?;
                }

                self.handle_control_request(*request, response)?;
            }
            RuntimeMessage::ControlDisconnected(request_id) => {
                if self
                    .pending_input_sequence
                    .as_ref()
                    .is_some_and(|pending| return pending.request.request_id == request_id)
                {
                    self.interrupt_input_sequence(
                        "action_cancelled",
                        "the action client disconnected",
                    )?;
                }

                self.screen_waiters
                    .retain(|waiter| return waiter.request_id != request_id);
            }
            RuntimeMessage::ControlServerFailed(reason) => {
                return Err(Error::terminal("serve control socket", reason));
            }
            RuntimeMessage::ChildStateChanged
            | RuntimeMessage::ControlServerStopped
            | RuntimeMessage::OutputQueued => {}
        }

        return Ok(());
    }
}

// Other commands reach the presented state only on error paths, which refresh it themselves.
const fn inspects_presented_screen(request: &ControlRequest) -> bool {
    return request.expected_presented_state_hash.is_some()
        || matches!(
            request.command,
            ControlCommand::Snapshot
                | ControlCommand::ScreenFrame { .. }
                | ControlCommand::WaitScreen { .. }
                | ControlCommand::CaptureStable { .. }
                | ControlCommand::MatchBaseline
                | ControlCommand::Activate { .. }
                | ControlCommand::Act { .. }
        );
}
