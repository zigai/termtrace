//! Actor inbox that serves control and lifecycle messages ahead of queued PTY output.

use super::model::RuntimeMessage;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SendError, TryRecvError, TrySendError},
        Arc,
    },
    time::Instant,
};

enum InboxItem {
    OutputQueued,
    Priority(RuntimeMessage),
    Ordered {
        watermark: u64,
        message: RuntimeMessage,
    },
}

impl InboxItem {
    fn into_message(self) -> RuntimeMessage {
        return match self {
            Self::OutputQueued => RuntimeMessage::OutputQueued,
            Self::Priority(message) | Self::Ordered { message, .. } => message,
        };
    }
}

/// Sending end for non-output runtime messages.
///
/// Terminal-affecting messages capture the current PTY read watermark so queued output read before
/// the mutation is applied first, while non-reordering messages keep immediate priority.
#[derive(Clone)]
pub(in crate::recording) struct RuntimeSender {
    sender: mpsc::SyncSender<InboxItem>,
    pty_reads: Arc<AtomicU64>,
}

impl RuntimeSender {
    fn wrap(&self, message: RuntimeMessage) -> InboxItem {
        if message.needs_output_ordering() {
            return InboxItem::Ordered {
                watermark: self.pty_reads.load(Ordering::Acquire),
                message,
            };
        }
        return InboxItem::Priority(message);
    }

    pub(in crate::recording) fn send(
        &self,
        message: RuntimeMessage,
    ) -> Result<(), SendError<RuntimeMessage>> {
        return self
            .sender
            .send(self.wrap(message))
            .map_err(|SendError(item)| return SendError(item.into_message()));
    }

    pub(in crate::recording) fn try_send(
        &self,
        message: RuntimeMessage,
    ) -> Result<(), TrySendError<RuntimeMessage>> {
        return self.sender.try_send(self.wrap(message)).map_err(|error| {
            return match error {
                TrySendError::Full(item) => TrySendError::Full(item.into_message()),
                TrySendError::Disconnected(item) => TrySendError::Disconnected(item.into_message()),
            };
        });
    }
}

/// Receiving end of the actor inbox.
///
/// PTY output travels on its own bounded queue, so a burst of output can fill only that queue
/// while control requests, signals, and resizes keep their place and are served first (subject to
/// output watermarks for terminal-affecting operations).
pub(super) struct RuntimeInbox {
    messages: mpsc::Receiver<InboxItem>,
    output: mpsc::Receiver<RuntimeMessage>,
    output_signalled: Arc<AtomicBool>,
    pending_ordered: RefCell<VecDeque<(u64, RuntimeMessage)>>,
    last_watermark: Cell<u64>,
    delivered_outputs: Cell<u64>,
    output_closed: Cell<bool>,
}

/// The actor dropped its inbox.
#[derive(Debug)]
pub(super) struct InboxClosed;

/// Sending end for the PTY reader, whose messages keep their order relative to each other.
pub(super) struct OutputSender {
    output: mpsc::SyncSender<RuntimeMessage>,
    wake: mpsc::SyncSender<InboxItem>,
    output_signalled: Arc<AtomicBool>,
    pty_reads: Arc<AtomicU64>,
}

/// Create an inbox whose message and output queues each hold `capacity` messages.
pub(super) fn runtime_inbox(
    capacity: usize,
    pty_reads: Arc<AtomicU64>,
) -> (RuntimeSender, OutputSender, RuntimeInbox) {
    let (sender, messages) = mpsc::sync_channel(capacity);
    let (output_sender, output) = mpsc::sync_channel(capacity);
    let output_signalled = Arc::new(AtomicBool::new(false));

    return (
        RuntimeSender {
            sender: sender.clone(),
            pty_reads: Arc::clone(&pty_reads),
        },
        OutputSender {
            output: output_sender,
            wake: sender,
            output_signalled: Arc::clone(&output_signalled),
            pty_reads,
        },
        RuntimeInbox {
            messages,
            output,
            output_signalled,
            pending_ordered: RefCell::new(VecDeque::new()),
            last_watermark: Cell::new(0),
            delivered_outputs: Cell::new(0),
            output_closed: Cell::new(false),
        },
    );
}

impl OutputSender {
    pub(super) fn send(&self, message: RuntimeMessage) -> Result<(), InboxClosed> {
        if matches!(message, RuntimeMessage::Output { .. }) {
            // Counted before the send so the actor and watermarked senders see it even when full.
            self.pty_reads.fetch_add(1, Ordering::Release);
        }

        self.output
            .send(message)
            .map_err(|_undelivered| return InboxClosed)?;

        // One wake-up stays outstanding until the actor next looks at the output queue.
        if !self.output_signalled.swap(true, Ordering::AcqRel) {
            self.wake
                .send(InboxItem::OutputQueued)
                .map_err(|_undelivered| return InboxClosed)?;
        }

        return Ok(());
    }
}

impl RuntimeInbox {
    fn push_ordered(&self, watermark: u64, message: RuntimeMessage) {
        let monotonic = watermark.max(self.last_watermark.get());
        self.last_watermark.set(monotonic);
        self.pending_ordered
            .borrow_mut()
            .push_back((monotonic, message));
    }

    fn pop_ready_ordered(&self) -> Option<RuntimeMessage> {
        let delivered = self.delivered_outputs.get();
        let output_closed = self.output_closed.get();
        let ready = self
            .pending_ordered
            .borrow()
            .front()
            .is_some_and(|(watermark, _)| return output_closed || delivered >= *watermark);

        if ready {
            return self
                .pending_ordered
                .borrow_mut()
                .pop_front()
                .map(|(_, message)| return message);
        }
        return None;
    }

    fn record_output_delivery(&self, message: &RuntimeMessage) {
        match message {
            RuntimeMessage::Output { .. } => {
                self.delivered_outputs
                    .set(self.delivered_outputs.get().saturating_add(1));
            }
            RuntimeMessage::OutputClosed | RuntimeMessage::ReadFailed(_) => {
                self.output_closed.set(true);
            }
            _ => {}
        }
    }

    /// Next message, preferring non-reordering messages first, then ordered messages whose output
    /// watermark has been reached, then queued PTY output.
    ///
    /// Waits until `deadline` when one is given, otherwise until a message arrives.
    pub(super) fn recv(
        &self,
        deadline: Option<Instant>,
    ) -> Result<RuntimeMessage, RecvTimeoutError> {
        loop {
            let mut messages_disconnected = false;
            loop {
                match self.messages.try_recv() {
                    Ok(InboxItem::OutputQueued) => {}
                    Ok(InboxItem::Priority(message)) => return Ok(message),
                    Ok(InboxItem::Ordered { watermark, message }) => {
                        self.push_ordered(watermark, message);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        messages_disconnected = true;
                        break;
                    }
                }
            }

            if let Some(message) = self.pop_ready_ordered() {
                return Ok(message);
            }

            // The swap acquires the reader's signal, so output sent before it is visible below.
            self.output_signalled.swap(false, Ordering::AcqRel);

            match self.output.try_recv() {
                Ok(message) => {
                    self.record_output_delivery(&message);
                    return Ok(message);
                }
                Err(TryRecvError::Disconnected) => {
                    self.output_closed.set(true);

                    if let Some((_, message)) = self.pending_ordered.borrow_mut().pop_front() {
                        return Ok(message);
                    }

                    if messages_disconnected {
                        return Err(RecvTimeoutError::Disconnected);
                    }
                }
                Err(TryRecvError::Empty) => {
                    if messages_disconnected {
                        if let Some((_, message)) = self.pending_ordered.borrow_mut().pop_front() {
                            return Ok(message);
                        }
                        return Err(RecvTimeoutError::Disconnected);
                    }
                }
            }

            let received = deadline.map_or_else(
                || {
                    return self
                        .messages
                        .recv()
                        .map_err(|_disconnected| return RecvTimeoutError::Disconnected);
                },
                |deadline| {
                    return self
                        .messages
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()));
                },
            );

            match received {
                Ok(InboxItem::OutputQueued) => {}
                Ok(InboxItem::Priority(message)) => return Ok(message),
                Ok(InboxItem::Ordered { watermark, message }) => {
                    self.push_ordered(watermark, message);
                }
                Err(RecvTimeoutError::Timeout) => return Err(RecvTimeoutError::Timeout),
                // The reader holds a message sender, so it has finished; drain what it left.
                Err(RecvTimeoutError::Disconnected) => {
                    self.output_closed.set(true);
                    if let Ok(message) = self.output.try_recv() {
                        self.record_output_delivery(&message);
                        return Ok(message);
                    }
                    return self
                        .pending_ordered
                        .borrow_mut()
                        .pop_front()
                        .map(|(_, message)| return message)
                        .ok_or(RecvTimeoutError::Disconnected);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::model::TerminalGeometry;
    use termtrace_model::protocol::control::{ControlCommand, ControlRequest};

    #[test]
    fn watermark_orders_resize_after_queued_output_while_priority_keeps_precedence() {
        let pty_reads = Arc::new(AtomicU64::new(0));
        let (sender, output, inbox) = runtime_inbox(8, pty_reads);

        output
            .send(RuntimeMessage::Output {
                data: b"old-width-1".to_vec(),
                observed: Instant::now(),
            })
            .expect("output 1");
        output
            .send(RuntimeMessage::Output {
                data: b"old-width-2".to_vec(),
                observed: Instant::now(),
            })
            .expect("output 2");

        let resize = TerminalGeometry {
            cols: 40,
            rows: 10,
            pixel_width: 400,
            pixel_height: 200,
        };
        sender
            .send(RuntimeMessage::Resize(resize))
            .expect("send resize");

        // Output arriving after the resize watermark must not overtake the resize.
        output
            .send(RuntimeMessage::Output {
                data: b"new-width-3".to_vec(),
                observed: Instant::now(),
            })
            .expect("output 3");

        // Non-reordering control/lifecycle messages keep immediate priority over everything.
        let (tx, _rx) = mpsc::sync_channel(1);
        let ping = ControlRequest::new(ControlCommand::Ping);
        sender
            .send(RuntimeMessage::Control {
                request: Box::new(ping),
                response: tx.into(),
            })
            .expect("send ping");
        sender
            .send(RuntimeMessage::ChildStateChanged)
            .expect("send child state");

        assert!(matches!(
            inbox.recv(None).expect("first"),
            RuntimeMessage::Control { .. }
        ));
        assert!(matches!(
            inbox.recv(None).expect("second"),
            RuntimeMessage::ChildStateChanged
        ));
        assert!(matches!(
            inbox.recv(None).expect("third"),
            RuntimeMessage::Output { data, .. } if data == b"old-width-1"
        ));
        assert!(matches!(
            inbox.recv(None).expect("fourth"),
            RuntimeMessage::Output { data, .. } if data == b"old-width-2"
        ));
        assert!(matches!(
            inbox.recv(None).expect("fifth"),
            RuntimeMessage::Resize(geometry) if geometry == resize
        ));
        assert!(matches!(
            inbox.recv(None).expect("sixth"),
            RuntimeMessage::Output { data, .. } if data == b"new-width-3"
        ));
    }
}
