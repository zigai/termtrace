//! Preserve an interactive PTY after a recorder failure without claiming complete evidence.

use super::{
    actor::SessionActor,
    inbox::RuntimeInbox,
    model::RuntimeMessage,
    presentation::MirrorFilter,
    process::host_signal,
    reply_fence::Release,
    termination::{DESCENDANT_DRAIN_TIMEOUT, HOST_SIGNAL_GRACE_PERIOD},
};
use crate::Error;
use std::{
    io::Write as _,
    mem::take,
    sync::mpsc::RecvTimeoutError,
    thread,
    time::{Duration, Instant},
};
use termtrace_evidence::{artifact::write_secure, event_log::CanonicalBoundary};
use termtrace_model::execution::event::Event;
use termtrace_model::protocol::{
    control::{ControlResponse, ControlResult, ProcessSignal, CONTROL_PROTOCOL_VERSION},
    mutation::MutationEffect,
};

const DISCONNECTED_CHILD_POLL: Duration = Duration::from_millis(20);

#[derive(serde::Serialize)]
struct RecordingHealth {
    version: u32,
    state: &'static str,
    complete_evidence: bool,
    degraded_started_monotonic_ns: u64,
    degraded_ended_monotonic_ns: Option<u64>,
    durable_boundary: CanonicalBoundary,
    observed_boundary: CanonicalBoundary,
    unrecorded_output_bytes: u64,
    unrecorded_input_bytes: u64,
    reason: &'static str,
}

/// Keep ownership of the terminal connection until the application actually exits.
/// No further agent mutations are admitted after the original recording error.
pub(super) fn preserve_terminal(
    actor: &mut SessionActor<'_>,
    receiver: &RuntimeInbox,
    error: &Error,
) {
    tracing::error!(%error, "recording degraded; preserving the interactive application");
    actor.fail_screen_waiters(
        "recording_degraded",
        "recording failed; interactive PTY forwarding continues",
    );
    let degraded_started_monotonic_ns = actor.event_log.elapsed_ns();
    let _boundary = actor.event_log.append(Event::HostError {
        code: "recording_degraded".to_owned(),
        message:
            "interactive forwarding continues; semantic control and input auditing are unavailable"
                .to_owned(),
    });
    actor.event_log.observe_durable();
    let path = actor
        .event_log
        .path()
        .with_file_name("recording-health.json");

    let mut unrecorded_output_bytes =
        u64::try_from(actor.progress.unrecorded_output.len()).unwrap_or(u64::MAX);

    let mut unrecorded_input_bytes = 0_u64;
    let unrecorded = take(&mut actor.progress.unrecorded_output);
    let mirrored = actor.live.mirror_unprocessed(unrecorded);
    let _mirror = actor
        .output
        .write_all(&mirrored)
        .and_then(|()| return actor.output.flush());

    let mut health = RecordingHealth {
        version: 1,
        state: "degraded",
        complete_evidence: false,
        degraded_started_monotonic_ns,
        degraded_ended_monotonic_ns: None,
        durable_boundary: actor.event_log.durable_boundary(),
        observed_boundary: actor.event_log.observed_boundary(),
        unrecorded_output_bytes,
        unrecorded_input_bytes,
        reason: "recording degraded; output capture continues when storage remains writable, but input and semantic auditing are incomplete",
    };

    if let Ok(bytes) = serde_json::to_vec(&health) {
        let _health = write_secure(&path, &bytes);
    }

    // Replies held for the outer terminal are still owed to the application.
    for release in actor.live.reply_fence.abandon() {
        let data = match release {
            Release::Input(data) => data,
            Release::Reply(reply) => reply.response,
        };
        let _reply = actor
            .spawned
            .writer
            .write_all(&data)
            .and_then(|()| return actor.spawned.writer.flush());
    }

    let mut output_closed = actor.termination.output_closed();
    let mut child_exited = actor.termination.child_exited();
    let mut exited_at = None;
    let mut signal_deadline = actor.termination.signal_kill_deadline();

    loop {
        let deadline = if child_exited {
            Some(*exited_at.get_or_insert_with(Instant::now) + DESCENDANT_DRAIN_TIMEOUT)
        } else {
            signal_deadline
        };
        let message = match receiver.recv(deadline) {
            Ok(RuntimeMessage::TerminalInputClosed) => {
                Ok(RuntimeMessage::HostSignal(ProcessSignal::Hangup))
            }
            message => message,
        };
        match message {
            Ok(RuntimeMessage::Output { data, observed }) => {
                if actor
                    .event_log
                    .append_observed_output_bytes(&data, Some(observed))
                    .is_err()
                {
                    unrecorded_output_bytes = unrecorded_output_bytes
                        .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
                }

                let mirrored = actor.live.mirror_unprocessed(data);
                let _mirror = actor
                    .output
                    .write_all(&mirrored)
                    .and_then(|()| return actor.output.flush());
            }
            Ok(RuntimeMessage::Input(data)) => {
                for release in actor.live.reply_fence.filter_input(data) {
                    let Release::Input(data) = release else {
                        continue;
                    };
                    unrecorded_input_bytes = unrecorded_input_bytes
                        .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));

                    let _input = actor
                        .spawned
                        .writer
                        .write_all(&data)
                        .and_then(|()| return actor.spawned.writer.flush());
                }
            }
            Ok(RuntimeMessage::Resize(geometry)) => {
                let _resize = actor.spawned.master.resize(geometry.into());
            }
            Ok(RuntimeMessage::HostSignal(signal)) => {
                signal_deadline
                    .get_or_insert_with(|| return Instant::now() + HOST_SIGNAL_GRACE_PERIOD);

                // This is an external user/lifecycle signal, not recorder-error cleanup.
                if let Some(group) = actor.spawned.process_group() {
                    let _signal = group.signal(host_signal(signal).0);
                }
            }
            Ok(RuntimeMessage::Control { request, response }) => {
                let _response = response.send(ControlResponse {
                    version: CONTROL_PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: ControlResult::Error {
                        code: "recording_degraded".to_owned(),
                        message: "canonical recording failed; use the attached terminal to control the preserved application".to_owned(),
                        effect: MutationEffect::NotApplied,
                        details: None,
                    },
                });
            }
            Ok(RuntimeMessage::OutputClosed | RuntimeMessage::ReadFailed(_)) => {
                if actor.live.mirror_filter == MirrorFilter::Queries {
                    actor.live.close_output();
                    let mirrored = take(&mut actor.live.mirror_output);
                    let _mirror = actor
                        .output
                        .write_all(&mirrored)
                        .and_then(|()| return actor.output.flush());
                }

                output_closed = true;
            }
            Err(RecvTimeoutError::Disconnected) => {
                output_closed = true;

                // Nothing can wake a closed inbox, so poll for the child's exit instead.
                thread::sleep(DISCONNECTED_CHILD_POLL);
            }
            Ok(
                RuntimeMessage::InputFailed(_)
                | RuntimeMessage::ControlDisconnected(_)
                | RuntimeMessage::ResizeFailed(_)
                | RuntimeMessage::ControlServerFailed(_)
                | RuntimeMessage::ControlServerStopped
                | RuntimeMessage::ChildStateChanged
                | RuntimeMessage::TerminalInputClosed
                | RuntimeMessage::OutputQueued
                | RuntimeMessage::OuterResizeReply { .. },
            )
            | Err(RecvTimeoutError::Timeout) => {}
        }

        if !child_exited && let Ok(status) = actor.spawned.child.try_wait() {
            child_exited = status.is_some();
        }

        if !child_exited
            && signal_deadline.is_some_and(|deadline| return Instant::now() >= deadline)
        {
            actor.spawned.kill_process_group();

            signal_deadline = None;
        }

        if child_exited {
            let exited = exited_at.get_or_insert_with(Instant::now);

            if output_closed || exited.elapsed() >= DESCENDANT_DRAIN_TIMEOUT {
                // Descendants retaining the PTY after the root exits follow normal lifecycle cleanup.
                if !output_closed {
                    actor.spawned.kill_process_group();
                }

                health.unrecorded_output_bytes = unrecorded_output_bytes;
                health.unrecorded_input_bytes = unrecorded_input_bytes;
                actor.event_log.observe_durable();
                health.degraded_ended_monotonic_ns = Some(actor.event_log.elapsed_ns());
                health.durable_boundary = actor.event_log.durable_boundary();
                health.observed_boundary = actor.event_log.observed_boundary();

                if let Ok(bytes) = serde_json::to_vec(&health) {
                    let _health = write_secure(&path, &bytes);
                }

                return;
            }
        }
    }
}
