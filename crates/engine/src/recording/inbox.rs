//! Actor inbox that serves control and lifecycle messages ahead of queued PTY output.

use super::model::RuntimeMessage;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
        Arc,
    },
    time::Instant,
};

/// Receiving end of the actor inbox.
///
/// PTY output travels on its own bounded queue, so a burst of output can fill only that queue
/// while control requests, signals, and resizes keep their place and are served first.
pub(super) struct RuntimeInbox {
    messages: mpsc::Receiver<RuntimeMessage>,
    output: mpsc::Receiver<RuntimeMessage>,
    output_signalled: Arc<AtomicBool>,
}

/// The actor dropped its inbox.
#[derive(Debug)]
pub(super) struct InboxClosed;

/// Sending end for the PTY reader, whose messages keep their order relative to each other.
pub(super) struct OutputSender {
    output: mpsc::SyncSender<RuntimeMessage>,
    wake: mpsc::SyncSender<RuntimeMessage>,
    output_signalled: Arc<AtomicBool>,
}

/// Create an inbox whose message and output queues each hold `capacity` messages.
pub(super) fn runtime_inbox(
    capacity: usize,
) -> (mpsc::SyncSender<RuntimeMessage>, OutputSender, RuntimeInbox) {
    let (sender, messages) = mpsc::sync_channel(capacity);
    let (output_sender, output) = mpsc::sync_channel(capacity);
    let output_signalled = Arc::new(AtomicBool::new(false));

    return (
        sender.clone(),
        OutputSender {
            output: output_sender,
            wake: sender,
            output_signalled: Arc::clone(&output_signalled),
        },
        RuntimeInbox {
            messages,
            output,
            output_signalled,
        },
    );
}

impl OutputSender {
    pub(super) fn send(&self, message: RuntimeMessage) -> Result<(), InboxClosed> {
        self.output
            .send(message)
            .map_err(|_undelivered| return InboxClosed)?;

        // One wake-up stays outstanding until the actor next looks at the output queue.
        if !self.output_signalled.swap(true, Ordering::AcqRel) {
            self.wake
                .send(RuntimeMessage::OutputQueued)
                .map_err(|_undelivered| return InboxClosed)?;
        }

        return Ok(());
    }
}

impl RuntimeInbox {
    /// Next message, preferring every non-output message already queued over queued output.
    ///
    /// Waits until `deadline` when one is given, otherwise until a message arrives.
    pub(super) fn recv(
        &self,
        deadline: Option<Instant>,
    ) -> Result<RuntimeMessage, RecvTimeoutError> {
        loop {
            match self.messages.try_recv() {
                Ok(RuntimeMessage::OutputQueued)
                | Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
                Ok(message) => return Ok(message),
            }

            // The swap acquires the reader's signal, so output sent before it is visible below.
            self.output_signalled.swap(false, Ordering::AcqRel);

            if let Ok(message) = self.output.try_recv() {
                return Ok(message);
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
                Ok(RuntimeMessage::OutputQueued) => {}
                Ok(message) => return Ok(message),
                Err(RecvTimeoutError::Timeout) => return Err(RecvTimeoutError::Timeout),
                // The reader holds a message sender, so it has finished; drain what it left.
                Err(RecvTimeoutError::Disconnected) => {
                    return self
                        .output
                        .try_recv()
                        .map_err(|_empty| return RecvTimeoutError::Disconnected);
                }
            }
        }
    }
}
