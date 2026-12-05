//! Authenticated control-socket transport and worker lifecycle.
//!
//! One thread serves every connection from a `poll()` reactor: it waits on the listener, the
//! shutdown pipes, each client socket, and a wake-up pipe the actor writes once it queues a
//! response, so idle connections cost no wake-ups.

use super::super::{
    inbox::RuntimeSender,
    model::{ResponseSender, RuntimeMessage},
    support::{finish_with_cleanup, terminal_error, thread_panicked},
};
use super::transport::{control_socket_address, validate_frame};
use crate::{Error, Result};
use nix::{
    errno::Errno,
    fcntl::OFlag,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::socket::{getsockopt, sockopt::PeerCredentials},
    unistd::{pipe, pipe2, read as fd_read, write as fd_write, Uid},
};
use std::{
    collections::VecDeque,
    io::{ErrorKind, Read as _, Write as _},
    mem::replace,
    os::fd::{AsFd as _, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use termtrace_model::{
    protocol::control::{
        ActionPostconditionResult, ControlErrorDetails, ControlPayload, ControlRequest,
        ControlResponse, ControlResult, ScreenFrameFailureDetails, CONTROL_PROTOCOL_VERSION,
        MAX_CONTROL_MESSAGE_BYTES,
    },
    protocol::mutation::MutationEffect,
    terminal::observation::ActorBoundaries,
    terminal::screen::{FrameDetail, ScreenFrame, ScreenFrameContent, ScreenFrameSource},
};
use uuid::Uuid;

pub(in crate::recording) struct ControlWorker {
    stop_accepting: OwnedFd,
    cancel: OwnedFd,
    thread: thread::JoinHandle<()>,
}

const MAX_CONTROL_CONNECTIONS: usize = 256;
const MAX_ACCEPT_BATCH: usize = 32;
const READ_BUFFER_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DISPATCH_RETRY: Duration = Duration::from_millis(10);

struct ConnectionPermit<'counter> {
    active: &'counter AtomicUsize,
}

impl<'counter> ConnectionPermit<'counter> {
    fn acquire(active: &'counter AtomicUsize, capacity: usize) -> Option<Self> {
        return active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                return (count < capacity).then_some(count + 1);
            })
            .ok()
            .map(|_| return Self { active });
    }
}

impl Drop for ConnectionPermit<'_> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(in crate::recording) fn spawn(
    socket_name: &str,
    sender: RuntimeSender,
) -> Result<ControlWorker> {
    let address = control_socket_address(socket_name)?;
    let listener = UnixListener::bind_addr(&address).map_err(|error| {
        return terminal_error("bind abstract control socket", error.to_string());
    })?;
    listener.set_nonblocking(true).map_err(|error| {
        return terminal_error("configure abstract control socket", error.to_string());
    })?;

    let (stop_accepting_read, stop_accepting) = pipe().map_err(|error| {
        return terminal_error(
            "create control listener cancellation pipe",
            error.to_string(),
        );
    })?;

    let (cancel_read, cancel) = pipe().map_err(|error| {
        return terminal_error(
            "create control request cancellation pipe",
            error.to_string(),
        );
    })?;

    let (wake_read, wake) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).map_err(|error| {
        return terminal_error("create control response wake-up pipe", error.to_string());
    })?;

    let thread = thread::Builder::new()
        .name("termtrace-control-server".to_owned())
        .spawn(move || {
            let server = ControlServer {
                listener: &listener,
                stop_accepting: &stop_accepting_read,
                cancel: &cancel_read,
                wake_read: &wake_read,
                wake: Arc::new(wake),
                sender: &sender,
            };

            if let Err(error) = server.run() {
                let reason = error.to_string();

                if let Err(delivery) = sender.try_send(RuntimeMessage::ControlServerFailed(reason))
                {
                    tracing::warn!(
                        %error,
                        %delivery,
                        "control server failure could not be delivered to the recording runtime"
                    );
                }
            }

            if sender.send(RuntimeMessage::ControlServerStopped).is_err() {
                tracing::debug!("recording runtime stopped before the control server finished");
            }
        })
        .map_err(|error| return terminal_error("spawn control server", error.to_string()))?;

    tracing::debug!(socket = socket_name, "abstract control socket ready");

    return Ok(ControlWorker {
        stop_accepting,
        cancel,
        thread,
    });
}

struct ControlServer<'server> {
    listener: &'server UnixListener,
    stop_accepting: &'server OwnedFd,
    cancel: &'server OwnedFd,
    wake_read: &'server OwnedFd,
    wake: Arc<OwnedFd>,
    sender: &'server RuntimeSender,
}

struct Connection<'counter> {
    stream: UnixStream,
    phase: Phase,
    _permit: ConnectionPermit<'counter>,
}

enum Phase {
    Reading {
        encoded: Vec<u8>,
        deadline: Instant,
    },
    Dispatching {
        message: Box<RuntimeMessage>,
        response: mpsc::Receiver<ControlResponse>,
        exchange: Exchange,
        retry_at: Instant,
    },
    Awaiting {
        response: mpsc::Receiver<ControlResponse>,
        exchange: Exchange,
    },
    Writing {
        payload: Vec<u8>,
        written: usize,
        deadline: Instant,
    },
    Closed,
}

struct Exchange {
    request_id: Uuid,
    deadline: Instant,
    response_timeout: Duration,
    unanswered: MutationEffect,
    success_effect: MutationEffect,
}

enum Transition {
    Wait(Phase),
    Next(Phase),
    Close,
}

struct Wakeup<'reactor> {
    revents: PollFlags,
    now: Instant,
    buffer: &'reactor mut [u8],
    disconnected: &'reactor mut VecDeque<Uuid>,
}

impl ControlServer<'_> {
    fn run(&self) -> Result<()> {
        let active = AtomicUsize::new(0);
        let mut connections: Vec<Connection<'_>> = Vec::new();
        let mut accepting = true;
        let mut buffer = vec![0_u8; READ_BUFFER_BYTES];

        let mut disconnected = VecDeque::new();

        loop {
            self.notify_disconnected(&mut disconnected);

            if !accepting && connections.is_empty() {
                return Ok(());
            }

            let now = Instant::now();
            let deadline = connections
                .iter()
                .filter_map(|connection| return connection.phase.deadline())
                .chain((!disconnected.is_empty()).then(|| return now + DISPATCH_RETRY))
                .min();
            let timeout = deadline.map_or(PollTimeout::NONE, |deadline| {
                let remaining = deadline.saturating_duration_since(now);
                return PollTimeout::try_from(remaining.as_nanos().div_ceil(1_000_000))
                    .unwrap_or(PollTimeout::MAX);
            });
            let (control_events, connection_events) = {
                let mut descriptors = vec![
                    PollFd::new(self.cancel.as_fd(), PollFlags::POLLIN),
                    PollFd::new(self.wake_read.as_fd(), PollFlags::POLLIN),
                ];

                if accepting {
                    descriptors.push(PollFd::new(self.stop_accepting.as_fd(), PollFlags::POLLIN));
                    descriptors.push(PollFd::new(self.listener.as_fd(), PollFlags::POLLIN));
                }

                let control_count = descriptors.len();
                descriptors.extend(connections.iter().map(|connection| {
                    return PollFd::new(connection.stream.as_fd(), connection.phase.interest());
                }));

                match poll(&mut descriptors, timeout) {
                    Ok(_) => {}
                    Err(Errno::EINTR) => continue,
                    Err(error) => {
                        return Err(terminal_error("poll control socket", error.to_string()));
                    }
                }

                let mut events = descriptors
                    .iter()
                    .map(|descriptor| return descriptor.revents().unwrap_or(PollFlags::empty()))
                    .collect::<Vec<_>>();
                let connection_events = events.split_off(control_count);
                (events, connection_events)
            };

            let ready = |index: usize| {
                return control_events.get(index).is_some_and(|events| {
                    return events.intersects(
                        PollFlags::POLLIN
                            | PollFlags::POLLHUP
                            | PollFlags::POLLERR
                            | PollFlags::POLLNVAL,
                    );
                });
            };
            if ready(0) {
                return Ok(());
            }

            if ready(1) {
                self.drain_wake_pipe()?;
            }

            let now = Instant::now();
            connections = connections
                .into_iter()
                .zip(connection_events)
                .filter_map(|(mut connection, revents)| {
                    let mut wakeup = Wakeup {
                        revents,
                        now,
                        buffer: &mut buffer,
                        disconnected: &mut disconnected,
                    };

                    return self
                        .advance(&mut connection, &mut wakeup)
                        .then_some(connection);
                })
                .collect();

            if accepting {
                if ready(3) {
                    self.accept_batch(&active, &mut connections)?;
                }

                if ready(2) {
                    accepting = false;
                }
            }
        }
    }

    fn accept_batch<'counter>(
        &self,
        active: &'counter AtomicUsize,
        connections: &mut Vec<Connection<'counter>>,
    ) -> Result<()> {
        for _ in 0..MAX_ACCEPT_BATCH {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) => {
                    return Err(terminal_error(
                        "accept control connection",
                        error.to_string(),
                    ));
                }
            };

            let Some(permit) = ConnectionPermit::acquire(active, MAX_CONTROL_CONNECTIONS) else {
                continue;
            };

            if let Err(error) = authenticate(&stream) {
                tracing::warn!(%error, "control connection failed");
                continue;
            }

            connections.push(Connection {
                stream,
                phase: Phase::Reading {
                    encoded: Vec::new(),
                    deadline: Instant::now() + REQUEST_TIMEOUT,
                },
                _permit: permit,
            });
        }

        return Ok(());
    }

    fn drain_wake_pipe(&self) -> Result<()> {
        let mut buffer = [0_u8; 64];
        loop {
            match fd_read(self.wake_read, &mut buffer) {
                Ok(0) | Err(Errno::EAGAIN) => return Ok(()),
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => {
                    return Err(terminal_error(
                        "read control response wake-up",
                        error.to_string(),
                    ));
                }
            }
        }
    }

    fn notify_disconnected(&self, disconnected: &mut VecDeque<Uuid>) {
        while let Some(request_id) = disconnected.pop_front() {
            match self
                .sender
                .try_send(RuntimeMessage::ControlDisconnected(request_id))
            {
                Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    disconnected.push_front(request_id);
                    return;
                }
            }
        }
    }

    /// Run one connection as far as it can go without blocking; `false` closes it.
    fn advance(&self, connection: &mut Connection<'_>, wakeup: &mut Wakeup<'_>) -> bool {
        let socket_idle = wakeup.revents.is_empty()
            && matches!(
                connection.phase,
                Phase::Reading { .. } | Phase::Writing { .. }
            )
            && connection
                .phase
                .deadline()
                .is_some_and(|deadline| return wakeup.now < deadline);

        if socket_idle {
            return true;
        }

        loop {
            let phase = replace(&mut connection.phase, Phase::Closed);
            let transition = match phase {
                Phase::Reading { encoded, deadline } => {
                    read_request(&mut connection.stream, encoded, deadline, wakeup)
                        .and_then(|read| return self.admit(read, wakeup.now))
                }
                Phase::Dispatching {
                    message,
                    response,
                    exchange,
                    retry_at,
                } => Ok(self.dispatch(message, response, exchange, retry_at, wakeup)),
                Phase::Awaiting { response, exchange } => {
                    Ok(await_response(response, exchange, wakeup))
                }
                Phase::Writing {
                    payload,
                    written,
                    deadline,
                } => write_response(
                    &mut connection.stream,
                    payload,
                    written,
                    deadline,
                    wakeup.now,
                ),
                Phase::Closed => Ok(Transition::Close),
            };

            // Readiness reported by poll applied to the phase that was waiting on it.
            wakeup.revents = PollFlags::empty();

            match transition {
                Ok(Transition::Next(phase)) => connection.phase = phase,
                Ok(Transition::Wait(phase)) => {
                    connection.phase = phase;
                    return true;
                }
                Ok(Transition::Close) => return false,
                Err(error) => {
                    tracing::warn!(%error, "control connection failed");
                    return false;
                }
            }
        }
    }

    fn admit(&self, read: ReadRequest, now: Instant) -> Result<Transition> {
        let (encoded, deadline) = match read {
            ReadRequest::Complete(encoded) => (encoded, None),
            ReadRequest::Pending { encoded, deadline } => (encoded, Some(deadline)),
            ReadRequest::Closed => return Ok(Transition::Close),
        };
        if let Some(deadline) = deadline {
            return Ok(Transition::Wait(Phase::Reading { encoded, deadline }));
        }

        validate_frame(&encoded)?;
        let request: ControlRequest = serde_json::from_slice(&encoded).map_err(|source| {
            return Error::InvalidJson {
                path: PathBuf::from("<control-socket>"),
                json_path: "$".to_owned(),
                source,
            };
        })?;

        if request.version != CONTROL_PROTOCOL_VERSION {
            let response = ControlResponse {
                version: CONTROL_PROTOCOL_VERSION,
                request_id: request.request_id,
                result: ControlResult::Error {
                    code: "unsupported_version".to_owned(),
                    message: format!("protocol version {} is unsupported", request.version),
                    effect: MutationEffect::NotApplied,
                    details: None,
                },
            };

            return writing(&response, MutationEffect::NotApplied, now + REQUEST_TIMEOUT)
                .map(Transition::Next);
        }

        let response_timeout = request.command.actor_response_timeout();
        let exchange = Exchange {
            request_id: request.request_id,
            deadline: now + response_timeout,
            response_timeout,
            unanswered: request.command.unanswered_effect(),
            success_effect: if request.command.is_mutation() {
                MutationEffect::Applied
            } else {
                MutationEffect::NotApplied
            },
        };

        let (response_sender, response) = mpsc::sync_channel(1);
        let message = Box::new(RuntimeMessage::Control {
            request: Box::new(request),
            response: ResponseSender::new(response_sender, Arc::clone(&self.wake)),
        });

        return Ok(Transition::Next(Phase::Dispatching {
            message,
            response,
            exchange,
            retry_at: now,
        }));
    }

    fn dispatch(
        &self,
        message: Box<RuntimeMessage>,
        response: mpsc::Receiver<ControlResponse>,
        exchange: Exchange,
        retry_at: Instant,
        wakeup: &Wakeup<'_>,
    ) -> Transition {
        // The request never reached the actor, so a departed client needs no notice.
        if hung_up(wakeup.revents) {
            return Transition::Close;
        }

        if wakeup.now >= exchange.deadline {
            return actor_failure(
                &exchange,
                "actor_unresponsive",
                "recording actor is unresponsive",
                MutationEffect::NotApplied,
                "dispatch control request",
                wakeup.now,
            );
        }

        if wakeup.now < retry_at {
            return Transition::Wait(Phase::Dispatching {
                message,
                response,
                exchange,
                retry_at,
            });
        }
        return match self.sender.try_send(*message) {
            Ok(()) => Transition::Next(Phase::Awaiting { response, exchange }),
            Err(mpsc::TrySendError::Full(message)) => {
                let retry_at = (wakeup.now + DISPATCH_RETRY).min(exchange.deadline);
                Transition::Wait(Phase::Dispatching {
                    message: Box::new(message),
                    response,
                    exchange,
                    retry_at,
                })
            }
            Err(mpsc::TrySendError::Disconnected(_)) => actor_failure(
                &exchange,
                "actor_disconnected",
                "recording actor disconnected",
                MutationEffect::NotApplied,
                "dispatch control request",
                wakeup.now,
            ),
        };
    }
}

fn authenticate(stream: &UnixStream) -> Result<()> {
    let credentials = getsockopt(stream, PeerCredentials)
        .map_err(|error| return terminal_error("authenticate control peer", error.to_string()))?;

    if credentials.uid() != Uid::effective().as_raw() {
        return Err(Error::ControlRejected {
            code: "unauthorized_peer".to_owned(),
            message: "control peer uid does not own this session".to_owned(),
        });
    }

    stream.set_nonblocking(true).map_err(|error| {
        return terminal_error(
            "configure nonblocking control connection",
            error.to_string(),
        );
    })?;

    return Ok(());
}

fn hung_up(revents: PollFlags) -> bool {
    return revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL);
}

impl Phase {
    fn interest(&self) -> PollFlags {
        return match self {
            Self::Reading { .. } => PollFlags::POLLIN,
            Self::Writing { .. } => PollFlags::POLLOUT,
            // Hang-ups are always reported, which is all a waiting exchange needs.
            Self::Dispatching { .. } | Self::Awaiting { .. } | Self::Closed => PollFlags::empty(),
        };
    }

    fn deadline(&self) -> Option<Instant> {
        return match self {
            Self::Reading { deadline, .. } | Self::Writing { deadline, .. } => Some(*deadline),
            Self::Dispatching {
                exchange, retry_at, ..
            } => Some((*retry_at).min(exchange.deadline)),
            Self::Awaiting { exchange, .. } => Some(exchange.deadline),
            Self::Closed => None,
        };
    }
}

enum ReadRequest {
    Complete(Vec<u8>),
    Pending { encoded: Vec<u8>, deadline: Instant },
    Closed,
}

fn read_request(
    stream: &mut UnixStream,
    mut encoded: Vec<u8>,
    deadline: Instant,
    wakeup: &mut Wakeup<'_>,
) -> Result<ReadRequest> {
    let max_bytes = usize::try_from(MAX_CONTROL_MESSAGE_BYTES).unwrap_or(usize::MAX);
    let too_large = || {
        return Error::ControlRejected {
            code: "request_too_large".to_owned(),
            message: format!("control request exceeds the {MAX_CONTROL_MESSAGE_BYTES}-byte limit"),
        };
    };

    loop {
        match stream.read(wakeup.buffer) {
            Ok(0) if encoded.is_empty() => return Ok(ReadRequest::Closed),
            // A request cut short by end of stream fails frame validation.
            Ok(0) => return Ok(ReadRequest::Complete(encoded)),
            Ok(count) => {
                let chunk = wakeup.buffer.get(..count).unwrap_or_default();

                if let Some(newline_index) = chunk.iter().position(|byte| return *byte == b'\n') {
                    if encoded.len().saturating_add(newline_index) > max_bytes {
                        return Err(too_large());
                    }

                    encoded.extend_from_slice(chunk.get(..=newline_index).unwrap_or_default());
                    return Ok(ReadRequest::Complete(encoded));
                }

                if encoded.len().saturating_add(count) > max_bytes {
                    return Err(too_large());
                }

                encoded.extend_from_slice(chunk);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(terminal_error("read control request", error.to_string()));
            }
        }
    }

    if wakeup.now >= deadline {
        return Err(terminal_error(
            "read control request",
            "request read deadline exceeded",
        ));
    }
    return Ok(ReadRequest::Pending { encoded, deadline });
}

fn await_response(
    response: mpsc::Receiver<ControlResponse>,
    exchange: Exchange,
    wakeup: &mut Wakeup<'_>,
) -> Transition {
    return match response.try_recv() {
        Ok(answer) => writing(
            &answer,
            exchange.success_effect,
            wakeup.now + exchange.response_timeout,
        )
        .map_or_else(
            |error| {
                tracing::warn!(%error, "control connection failed");
                return Transition::Close;
            },
            Transition::Next,
        ),
        Err(mpsc::TryRecvError::Empty) if hung_up(wakeup.revents) => {
            wakeup.disconnected.push_back(exchange.request_id);
            Transition::Close
        }
        Err(mpsc::TryRecvError::Empty) if wakeup.now < exchange.deadline => {
            Transition::Wait(Phase::Awaiting { response, exchange })
        }
        Err(mpsc::TryRecvError::Empty) => actor_failure(
            &exchange,
            "actor_unresponsive",
            "recording actor is unresponsive",
            exchange.unanswered,
            "wait for control response",
            wakeup.now,
        ),
        Err(mpsc::TryRecvError::Disconnected) => actor_failure(
            &exchange,
            "actor_disconnected",
            "recording actor disconnected",
            exchange.unanswered,
            "wait for control response",
            wakeup.now,
        ),
    };
}

/// Report an actor failure to the client, then close the connection as failed.
fn actor_failure(
    exchange: &Exchange,
    code: &str,
    message: &'static str,
    effect: MutationEffect,
    operation: &'static str,
    now: Instant,
) -> Transition {
    tracing::warn!(error = %terminal_error(operation, message), "control connection failed");

    let response = ControlResponse {
        version: CONTROL_PROTOCOL_VERSION,
        request_id: exchange.request_id,
        result: ControlResult::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            effect,
            details: None,
        },
    };

    return writing(
        &response,
        MutationEffect::NotApplied,
        now + exchange.response_timeout,
    )
    .map_or_else(
        |error| {
            tracing::debug!(%error, "could not report actor failure to control client");
            return Transition::Close;
        },
        Transition::Next,
    );
}

fn writing(
    response: &ControlResponse,
    success_effect: MutationEffect,
    deadline: Instant,
) -> Result<Phase> {
    return encode_response(response, success_effect).map(|payload| {
        return Phase::Writing {
            payload,
            written: 0,
            deadline,
        };
    });
}

fn write_response(
    stream: &mut UnixStream,
    payload: Vec<u8>,
    mut written: usize,
    deadline: Instant,
    now: Instant,
) -> Result<Transition> {
    while let Some(remaining) = payload.get(written..)
        && !remaining.is_empty()
    {
        match stream.write(remaining) {
            Ok(0) => {
                return Err(terminal_error(
                    "write control response",
                    "control peer closed connection prematurely",
                ));
            }
            Ok(count) => written = written.saturating_add(count),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if now >= deadline {
                    return Err(terminal_error(
                        "write control response",
                        "response write deadline exceeded",
                    ));
                }
                return Ok(Transition::Wait(Phase::Writing {
                    payload,
                    written,
                    deadline,
                }));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(terminal_error("write control response", error.to_string()));
            }
        }
    }

    return Ok(Transition::Close);
}

fn encode_response(response: &ControlResponse, success_effect: MutationEffect) -> Result<Vec<u8>> {
    let encoded = serde_json::to_vec(response).map_err(|source| {
        return Error::InvalidJson {
            path: PathBuf::from("<control-socket>"),
            json_path: "$".to_owned(),
            source,
        };
    })?;

    let response_bytes = u64::try_from(encoded.len().saturating_add(1)).unwrap_or(u64::MAX);
    let mut payload = if response_bytes > MAX_CONTROL_MESSAGE_BYTES {
        let (code, message, details) = oversized_response_error(response, response_bytes);
        let effect = match &response.result {
            ControlResult::Ok { .. } => success_effect,
            ControlResult::Error { effect, .. } => *effect,
        };

        serde_json::to_vec(&ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: response.request_id,
            result: ControlResult::Error {
                code,
                message,
                effect,
                details,
            },
        })
        .map_err(|source| {
            return Error::InvalidJson {
                path: PathBuf::from("<control-socket>"),
                json_path: "$".to_owned(),
                source,
            };
        })?
    } else {
        encoded
    };
    payload.push(b'\n');
    return Ok(payload);
}

fn oversized_response_error(
    response: &ControlResponse,
    response_bytes: u64,
) -> (String, String, Option<ControlErrorDetails>) {
    let ControlResult::Ok { data } = &response.result else {
        return (
            "response_too_large".to_owned(),
            format!("complete control response exceeds the {MAX_CONTROL_MESSAGE_BYTES}-byte limit"),
            None,
        );
    };
    let Some((frame, boundaries, scope)) = rich_response_context(data) else {
        return (
            "response_too_large".to_owned(),
            format!("complete control response exceeds the {MAX_CONTROL_MESSAGE_BYTES}-byte limit"),
            None,
        );
    };
    let detail = match &frame.data {
        ScreenFrameContent::None => FrameDetail::None,
        ScreenFrameContent::Text { .. } => FrameDetail::Text,
        ScreenFrameContent::Spans { .. } => FrameDetail::Spans,
        ScreenFrameContent::Cells { .. } => FrameDetail::Cells,
    };

    return (
        "screen_frame_resource_limit".to_owned(),
        format!("complete control response exceeds the {MAX_CONTROL_MESSAGE_BYTES}-byte limit"),
        Some(ControlErrorDetails {
            current_presented_state_hash: frame.state_hash.clone(),
            boundaries,
            scope: scope.to_owned(),
            input_sequence: None,
            screen_frame: Some(ScreenFrameFailureDetails {
                detail: Some(detail),
                region: Some(frame.requested_region),
                region_reason: None,
                cols: Some(frame.geometry.cols),
                rows: Some(frame.geometry.rows),
                limit_kind: Some("response_bytes".to_owned()),
                requested: Some(response_bytes),
                maximum: Some(MAX_CONTROL_MESSAGE_BYTES),
            }),
        }),
    );
}

fn rich_response_context(
    data: &ControlPayload,
) -> Option<(&ScreenFrame, ActorBoundaries, &'static str)> {
    let (frame, boundaries, scope) = match data {
        ControlPayload::ScreenFrame { frame } => (
            frame,
            actor_frame_boundaries(frame)?,
            "screen_frame_response",
        ),
        ControlPayload::StableSnapshot { frame, .. } => (
            frame,
            actor_frame_boundaries(frame)?,
            "stable_snapshot_response",
        ),
        ControlPayload::ScreenWait { frame, .. } => (
            frame,
            actor_frame_boundaries(frame)?,
            "screen_wait_response",
        ),
        ControlPayload::ActionApplied {
            postcondition,
            boundaries,
            ..
        } => {
            let frame = match postcondition {
                ActionPostconditionResult::None { frame, .. }
                | ActionPostconditionResult::Idle { frame, .. }
                | ActionPostconditionResult::Screen { frame, .. } => frame.as_ref()?,
            };

            (frame, boundaries.clone(), "action_response")
        }
        _ => return None,
    };
    return Some((frame, boundaries, scope));
}

fn actor_frame_boundaries(frame: &ScreenFrame) -> Option<ActorBoundaries> {
    let ScreenFrameSource::Actor { boundaries, .. } = &frame.source else {
        return None;
    };
    return Some(boundaries.clone());
}

impl ControlWorker {
    pub(in crate::recording) fn begin_shutdown(&self) -> Result<()> {
        return match fd_write(&self.stop_accepting, b"x") {
            Ok(_) | Err(Errno::EPIPE) => Ok(()),
            Err(error) => Err(terminal_error(
                "stop accepting control connections",
                error.to_string(),
            )),
        };
    }

    pub(in crate::recording) fn stop(self) -> Result<()> {
        let stop_accepting_result = self.begin_shutdown();
        let cancel_result = match fd_write(&self.cancel, b"x") {
            Ok(_) | Err(Errno::EPIPE) => Ok(()),
            Err(error) => Err(terminal_error("cancel control server", error.to_string())),
        };

        let join_result = self
            .thread
            .join()
            .map_err(|payload| return thread_panicked("join control server", payload));

        let result = finish_with_cleanup(stop_accepting_result, cancel_result);

        return finish_with_cleanup(result, join_result);
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::inbox::runtime_inbox;
    use super::*;
    use std::sync::Barrier;
    use termtrace_evidence::event_log::CanonicalBoundary;
    use termtrace_model::protocol::control::{
        ActionInputResult, ControlCommand, ScreenPostconditionQuality,
    };
    use termtrace_model::{
        terminal::observation::ActorBoundaries, terminal::observation::CaptureQuality,
        terminal::screen::ScreenProjectionRequest,
    };
    use termtrace_terminal::{project_screen_frame, GhosttyVt};
    use uuid::Uuid;

    fn boundaries() -> ActorBoundaries {
        let boundary = CanonicalBoundary {
            next_event_seq: 7,
            event_hash: "a".repeat(64),
            output_bytes: 11,
        };

        return ActorBoundaries {
            durable: boundary.clone(),
            observed: boundary,
        };
    }

    fn actor_frame() -> ScreenFrame {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("terminal");
        terminal.write(b"READY");
        let state = terminal.snapshot().expect("semantic state");

        return project_screen_frame(
            &state,
            &ScreenProjectionRequest::default(),
            ScreenFrameSource::Actor {
                session_id: Uuid::nil(),
                state_id: 0,
                boundaries: boundaries(),
                observed_monotonic_ns: 13,
            },
            true,
            CaptureQuality::Live,
        )
        .expect("screen frame");
    }

    #[test]
    fn oversized_rich_response_retains_typed_response_limit_details() {
        let frame = actor_frame();
        let response = ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: Uuid::nil(),
            result: ControlResult::Ok {
                data: ControlPayload::ScreenFrame { frame },
            },
        };
        let (code, _, details) =
            oversized_response_error(&response, MAX_CONTROL_MESSAGE_BYTES + 37);

        assert_eq!(code, "screen_frame_resource_limit");

        let details = details.expect("rich response details");
        let screen = details.screen_frame.expect("screen-frame details");

        assert_eq!(screen.limit_kind.as_deref(), Some("response_bytes"));
        assert_eq!(screen.requested, Some(MAX_CONTROL_MESSAGE_BYTES + 37));
        assert_eq!(screen.maximum, Some(MAX_CONTROL_MESSAGE_BYTES));
        assert_eq!(screen.detail, Some(FrameDetail::Spans));
    }

    #[test]
    fn oversized_non_rich_response_is_not_misclassified_as_a_screen_frame() {
        let response = ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: Uuid::nil(),
            result: ControlResult::Ok {
                data: ControlPayload::Acknowledged {
                    boundaries: boundaries(),
                },
            },
        };
        let (code, _, details) = oversized_response_error(&response, MAX_CONTROL_MESSAGE_BYTES + 1);
        assert_eq!(code, "response_too_large");
        assert!(details.is_none());
    }

    #[test]
    fn oversized_action_applied_response_retains_action_response_scope() {
        let frame = actor_frame();
        let response = ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: Uuid::nil(),
            result: ControlResult::Ok {
                data: ControlPayload::ActionApplied {
                    input: ActionInputResult {
                        sequence_id: Uuid::nil(),
                        atom_count: 1,
                        bytes_written: 4,
                        first_intent_event_seq: 1,
                        last_result_event_seq: 2,
                        pace_ns: 0,
                        atoms: Vec::new(),
                    },
                    postcondition: ActionPostconditionResult::Screen {
                        matched_row: None,
                        matched_text: None,
                        matched: true,
                        quality: ScreenPostconditionQuality::MatchedUnsettled,
                        state_hash: None,
                        frame: Some(frame),
                    },
                    boundaries: boundaries(),
                },
            },
        };
        let (code, _, details) =
            oversized_response_error(&response, MAX_CONTROL_MESSAGE_BYTES + 42);

        assert_eq!(code, "screen_frame_resource_limit");

        let details = details.expect("action response details");

        assert_eq!(details.scope, "action_response");

        let screen = details.screen_frame.expect("screen-frame details");

        assert_eq!(screen.limit_kind.as_deref(), Some("response_bytes"));
        assert_eq!(screen.requested, Some(MAX_CONTROL_MESSAGE_BYTES + 42));
        assert_eq!(screen.maximum, Some(MAX_CONTROL_MESSAGE_BYTES));
        assert_eq!(screen.detail, Some(FrameDetail::Spans));
    }

    #[test]
    fn canvas_4k_lightweight_text_projection_stays_compact_compared_to_rich_spans() {
        let mut terminal = GhosttyVt::new(384, 108, 0).expect("4K terminal");
        terminal.write(b"READY\r\nCOUNT:1:test");
        let state = terminal.snapshot().expect("semantic state");

        let spans_frame = project_screen_frame(
            &state,
            &ScreenProjectionRequest::default(),
            ScreenFrameSource::Actor {
                session_id: Uuid::nil(),
                state_id: 0,
                boundaries: boundaries(),
                observed_monotonic_ns: 13,
            },
            true,
            CaptureQuality::Live,
        )
        .expect("spans frame");

        let spans_response = ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: Uuid::nil(),
            result: ControlResult::Ok {
                data: ControlPayload::ActionApplied {
                    input: ActionInputResult {
                        sequence_id: Uuid::nil(),
                        atom_count: 1,
                        bytes_written: 4,
                        first_intent_event_seq: 1,
                        last_result_event_seq: 2,
                        pace_ns: 0,
                        atoms: Vec::new(),
                    },
                    postcondition: ActionPostconditionResult::Screen {
                        matched_row: None,
                        matched_text: None,
                        matched: true,
                        quality: ScreenPostconditionQuality::MatchedUnsettled,
                        state_hash: None,
                        frame: Some(spans_frame),
                    },
                    boundaries: boundaries(),
                },
            },
        };
        let spans_bytes = serde_json::to_vec(&spans_response)
            .expect("spans json")
            .len();
        assert!(spans_bytes > 1_500_000);

        let text_frame = project_screen_frame(
            &state,
            &ScreenProjectionRequest {
                detail: FrameDetail::Text,
                region: None,
            },
            ScreenFrameSource::Actor {
                session_id: Uuid::nil(),
                state_id: 0,
                boundaries: boundaries(),
                observed_monotonic_ns: 13,
            },
            true,
            CaptureQuality::Live,
        )
        .expect("text frame");

        let text_response = ControlResponse {
            version: CONTROL_PROTOCOL_VERSION,
            request_id: Uuid::nil(),
            result: ControlResult::Ok {
                data: ControlPayload::ActionApplied {
                    input: ActionInputResult {
                        sequence_id: Uuid::nil(),
                        atom_count: 1,
                        bytes_written: 4,
                        first_intent_event_seq: 1,
                        last_result_event_seq: 2,
                        pace_ns: 0,
                        atoms: Vec::new(),
                    },
                    postcondition: ActionPostconditionResult::Screen {
                        matched_row: None,
                        matched_text: None,
                        matched: true,
                        quality: ScreenPostconditionQuality::MatchedUnsettled,
                        state_hash: None,
                        frame: Some(text_frame),
                    },
                    boundaries: boundaries(),
                },
            },
        };
        let text_bytes = serde_json::to_vec(&text_response).expect("text json").len();
        assert!(text_bytes < 100_000);
        assert!(text_bytes < spans_bytes / 15);
    }

    #[test]
    fn connection_limiter_never_oversubscribes_or_leaks() {
        let active = AtomicUsize::new(0);
        let barrier = Barrier::new(2);

        thread::scope(|scope| {
            let permit = ConnectionPermit::acquire(&active, 1).expect("first connection");
            scope.spawn(|| {
                assert!(ConnectionPermit::acquire(&active, 1).is_none());

                barrier.wait();
                barrier.wait();

                let _permit = ConnectionPermit::acquire(&active, 1).expect("released capacity");

                assert!(ConnectionPermit::acquire(&active, 1).is_none());
            });

            barrier.wait();

            drop(permit);

            barrier.wait();
        });

        let _permit = ConnectionPermit::acquire(&active, 1).expect("worker released capacity");

        assert!(ConnectionPermit::acquire(&active, 1).is_none());
    }

    #[test]
    fn incomplete_request_read_is_interrupted_promptly_on_shutdown() {
        let (sender, _output, _receiver) = runtime_inbox(1, Arc::default());
        let socket_name = format!("termtrace-test-h1-{}", Uuid::now_v7());
        let worker = spawn(&socket_name, sender).expect("control server");
        let socket = control_socket_address(&socket_name).expect("socket address");
        let mut client = UnixStream::connect_addr(&socket).expect("connect client");
        client.write_all(b"{\"version\":5").expect("partial write");
        client.flush().expect("flush partial write");

        let start = Instant::now();

        worker.stop().expect("stop control server");

        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "shutdown took {elapsed:?}, expected < 1s"
        );
    }

    #[test]
    fn dropping_response_sender_wakes_control_reactor_promptly() {
        let (sender, _output, receiver) = runtime_inbox(1, Arc::default());
        let socket_name = format!("termtrace-test-drop-{}", Uuid::now_v7());
        let worker = spawn(&socket_name, sender).expect("control server");
        let socket = control_socket_address(&socket_name).expect("socket address");

        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect_addr(&socket).expect("connect client");
            let request = ControlRequest::new(ControlCommand::Ping);
            serde_json::to_writer(&mut stream, &request).expect("encode request");
            stream.write_all(b"\n").expect("terminate request");

            let mut encoded = Vec::new();
            stream.read_to_end(&mut encoded).expect("read response");
            return serde_json::from_slice::<ControlResponse>(&encoded).expect("decode response");
        });

        let pending = receiver
            .recv(Some(Instant::now() + Duration::from_secs(1)))
            .expect("receive control message");

        let start = Instant::now();

        drop(pending);

        let response = client.join().expect("join client");

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "reactor wakeup after dropped ResponseSender took {:?}",
            start.elapsed()
        );
        assert!(matches!(
            &response.result,
            ControlResult::Error { code, .. } if code == "actor_disconnected"
        ));

        worker.stop().expect("stop control server");
    }

    #[test]
    fn dispatch_rejects_expired_deadline_before_retry_or_enqueue() {
        let (sender, _output, receiver) = runtime_inbox(1, Arc::default());
        let (wake_read, wake_write) =
            pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).expect("wake pipe");

        let (_stop_r, stop_w) = pipe().expect("stop pipe");
        let (_cancel_r, cancel_w) = pipe().expect("cancel pipe");
        let listener = UnixListener::bind_addr(
            &control_socket_address(&format!("termtrace-test-exp-{}", Uuid::now_v7()))
                .expect("addr"),
        )
        .expect("bind");

        let server = ControlServer {
            listener: &listener,
            stop_accepting: &stop_w,
            cancel: &cancel_w,
            wake_read: &wake_read,
            wake: Arc::new(wake_write),
            sender: &sender,
        };

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        let now = started + Duration::from_millis(1);
        let exchange = Exchange {
            request_id: Uuid::now_v7(),
            deadline: started,
            response_timeout: Duration::from_secs(1),
            unanswered: MutationEffect::Unknown,
            success_effect: MutationEffect::Applied,
        };

        let message = Box::new(RuntimeMessage::Control {
            request: Box::new(ControlRequest::new(ControlCommand::Ping)),
            response: ResponseSender::new(resp_tx, Arc::clone(&server.wake)),
        });

        let mut buffer = [0_u8; 64];
        let mut disconnected = VecDeque::new();
        let wakeup = Wakeup {
            revents: PollFlags::empty(),
            now,
            buffer: &mut buffer,
            disconnected: &mut disconnected,
        };

        // Even though `retry_at` is in the future and the inbox has space, expiration wins.
        let transition = server.dispatch(
            message,
            resp_rx,
            exchange,
            now + Duration::from_secs(5),
            &wakeup,
        );
        assert!(matches!(
            transition,
            Transition::Next(Phase::Writing { .. })
        ));
        assert!(receiver
            .recv(Some(now + Duration::from_millis(20)))
            .is_err());
    }
}
