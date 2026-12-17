use crate::failure::Failure;
use crate::methods::{self, Registry};
use crate::protocol::{
    self, Encoded, Incoming, Responder, CANCEL, METHOD_NOT_FOUND, NOT_INITIALIZED,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::error::Error as StdError;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use termtrace_model::error::format_error_chain;
use termtrace_sdk::client::Terminal;
use termtrace_sdk::instrumentation::Instrumentation;
use termtrace_sdk::locator::WaitCancellation;

/// Server state shared by every request thread.
pub(crate) struct Server {
    terminal: OnceLock<Terminal>,
    pub(crate) recordings: Handles<methods::recording::Recording>,
    pub(crate) originals: Handles<methods::original::Original>,
    pub(crate) emitters: Handles<Instrumentation>,
    cancellations: Mutex<HashMap<String, WaitCancellation>>,
}

/// What one method call can reach.
pub(crate) struct Call<'server> {
    pub(crate) server: &'server Server,
    pub(crate) cancellation: WaitCancellation,
}

impl Call<'_> {
    pub(crate) fn terminal(&self) -> Result<Terminal, Failure> {
        return self.server.terminal().cloned();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelParams {
    id: Value,
}

impl Server {
    pub(crate) fn run(input: impl BufRead, output: impl Write + Send + 'static) -> io::Result<()> {
        let server = Arc::new(Self {
            terminal: OnceLock::new(),
            recordings: Handles::new("recording"),
            originals: Handles::new("original"),
            emitters: Handles::new("emitter"),
            cancellations: Mutex::new(HashMap::new()),
        });

        let registry = Arc::new(methods::registry());
        let responder = Responder::new(output);
        let workers = Workers::new();
        let served = server.serve(input, &registry, &responder, &workers);

        // Requests accepted before end of input still owe their responses.
        workers.finish();

        server.recordings.clear();
        server.originals.clear();
        server.emitters.clear();
        return served;
    }

    fn serve(
        self: &Arc<Self>,
        input: impl BufRead,
        registry: &Arc<Registry>,
        responder: &Responder,
        workers: &Arc<Workers>,
    ) -> io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            match protocol::parse(&line) {
                Ok(Incoming::Request { id, method, params }) => {
                    if method == methods::INITIALIZE {
                        responder.respond(&id, self.initialize(&params, &id))?;
                        continue;
                    }

                    if self.terminal.get().is_none() {
                        let failure = Failure::protocol(
                            NOT_INITIALIZED,
                            format!("call initialize before {method}"),
                        );

                        responder.respond(&id, Err(failure))?;
                        continue;
                    }

                    self.dispatch(registry, responder, workers, id, method, params);
                }
                Ok(Incoming::Notification { method, params }) => {
                    if method == CANCEL
                        && let Ok(CancelParams { id }) = serde_json::from_str(params.get())
                    {
                        self.cancel(&id);
                    }
                }
                Err((id, failure)) => responder.respond(&id, Err(failure))?,
            }
        }
        return Ok(());
    }

    fn initialize(&self, params: &RawValue, id: &Value) -> Result<Encoded, Failure> {
        let params: methods::termtrace::InitializeParams = serde_json::from_str(params.get())
            .map_err(|error| return Failure::invalid_params(format_error_chain(&error)))?;
        let terminal = params.terminal();

        if self.terminal.set(terminal).is_err() {
            return Err(Failure::plain("initialize was already called".to_owned()));
        }
        return protocol::encode(id, &methods::termtrace::InitializeResult::current())
            .map_err(|error| return Failure::internal(format_error_chain(&error)));
    }

    fn terminal(&self) -> Result<&Terminal, Failure> {
        return self.terminal.get().ok_or_else(|| {
            return Failure::protocol(NOT_INITIALIZED, "call initialize first".to_owned());
        });
    }

    fn dispatch(
        self: &Arc<Self>,
        registry: &Arc<Registry>,
        responder: &Responder,
        workers: &Arc<Workers>,
        id: Value,
        method: String,
        params: Box<RawValue>,
    ) {
        let Some(entry) = registry.get(method.as_str()).cloned() else {
            let failure = Failure::protocol(METHOD_NOT_FOUND, format!("unknown method `{method}`"));
            if let Err(error) = responder.respond(&id, Err(failure)) {
                report_write_failure(&error);
            }

            return;
        };

        let server = Arc::clone(self);
        let job_responder = responder.clone();
        let cancellation = WaitCancellation::default();
        let key = id.to_string();
        let job_key = key.clone();
        let job_id = id.clone();
        let job_method = method.clone();

        self.lock_cancellations()
            .insert(key.clone(), cancellation.clone());

        if let Err(error) = workers.submit(Box::new(move || {
            let call = Call {
                server: &server,
                cancellation,
            };

            let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                return (entry.invoke)(&call, &params, &job_id);
            }))
            .unwrap_or_else(|panic| {
                let reason = panic
                    .downcast_ref::<&str>()
                    .map(|text| return (*text).to_owned())
                    .or_else(|| return panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| return "method panicked".to_owned());

                return Err(Failure::internal(format!(
                    "{job_method} panicked: {reason}"
                )));
            });

            server.lock_cancellations().remove(&job_key);

            if let Err(error) = job_responder.respond(&job_id, outcome) {
                report_write_failure(&error);
            }
        })) {
            self.lock_cancellations().remove(&key);

            let failure = Failure::internal(format!(
                "worker pool unavailable for `{method}`: {}",
                format_error_chain(&error)
            ));

            if let Err(error) = responder.respond(&id, Err(failure)) {
                report_write_failure(&error);
            }
        }
    }

    fn cancel(&self, id: &Value) {
        if let Some(cancellation) = self.lock_cancellations().get(&id.to_string()) {
            cancellation.cancel();
        }
    }

    fn lock_cancellations(&self) -> MutexGuard<'_, HashMap<String, WaitCancellation>> {
        return self
            .cancellations
            .lock()
            .unwrap_or_else(|poisoned| return poisoned.into_inner());
    }
}

fn report_write_failure(error: &io::Error) {
    let mut stderr = io::stderr().lock();
    // The client is gone once its pipe closes; stderr is the only place left to report it.
    let _ignored = writeln!(
        stderr,
        "termtrace sdk-server: cannot write response: {error}"
    );
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Debug)]
enum SubmitError {
    ShuttingDown,
    LimitReached(usize),
    Spawn(io::Error),
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return match self {
            Self::ShuttingDown => write!(f, "server is shutting down"),
            Self::LimitReached(limit) => {
                write!(f, "worker limit of {limit} concurrent requests reached")
            }
            Self::Spawn(_) => write!(f, "could not spawn worker thread"),
        };
    }
}

impl StdError for SubmitError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        return match self {
            Self::Spawn(source) => Some(source),
            Self::ShuttingDown | Self::LimitReached(_) => None,
        };
    }
}

const MAX_WORKERS: usize = 64;
const MAX_WARM_IDLE_WORKERS: usize = 4;
const IDLE_WORKER_TIMEOUT: Duration = Duration::from_secs(30);

// Each request gets a worker of its own: an idle one when available, otherwise a new one up to
// `max_workers`, so a blocking call never delays another, including the cancellation it waits for.
struct Workers {
    state: Mutex<WorkerState>,
    wake: Condvar,
    max_workers: usize,
    max_idle: usize,
    idle_timeout: Duration,
}

#[derive(Default)]
struct WorkerState {
    jobs: VecDeque<Job>,
    // Workers currently waiting in `wait_timeout`.
    idle: usize,
    // Live worker threads (either executing a job or waiting idle).
    active: usize,
    finished: bool,
    threads: Vec<JoinHandle<()>>,
}

impl Workers {
    fn new() -> Arc<Self> {
        return Self::with_limits(MAX_WORKERS, MAX_WARM_IDLE_WORKERS, IDLE_WORKER_TIMEOUT);
    }

    fn with_limits(max_workers: usize, max_idle: usize, idle_timeout: Duration) -> Arc<Self> {
        return Arc::new(Self {
            state: Mutex::new(WorkerState::default()),
            wake: Condvar::new(),
            max_workers,
            max_idle,
            idle_timeout,
        });
    }

    fn lock(&self) -> MutexGuard<'_, WorkerState> {
        return self
            .state
            .lock()
            .unwrap_or_else(|poisoned| return poisoned.into_inner());
    }

    fn submit(self: &Arc<Self>, job: Job) -> Result<(), SubmitError> {
        let mut state = self.lock();
        if state.finished {
            return Err(SubmitError::ShuttingDown);
        }

        if state.idle > state.jobs.len() {
            state.jobs.push_back(job);
            drop(state);

            self.wake.notify_one();
            return Ok(());
        }

        state.threads.retain(|thread| return !thread.is_finished());
        if state.active >= self.max_workers {
            return Err(SubmitError::LimitReached(self.max_workers));
        }

        let workers = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("sdk-worker".to_owned())
            .spawn(move || return workers.work())
            .map_err(SubmitError::Spawn)?;

        state.active = state.active.saturating_add(1);
        state.threads.push(handle);
        state.jobs.push_back(job);
        return Ok(());
    }

    fn work(&self) {
        let mut state = self.lock();
        loop {
            if let Some(job) = state.jobs.pop_front() {
                drop(state);

                job();
                state = self.lock();

                continue;
            }

            if state.finished {
                state.active = state.active.saturating_sub(1);
                return;
            }

            state.idle = state.idle.saturating_add(1);
            let (next_state, wait_result) = self
                .wake
                .wait_timeout(state, self.idle_timeout)
                .unwrap_or_else(|poisoned| return poisoned.into_inner());
            state = next_state;
            state.idle = state.idle.saturating_sub(1);

            if state.jobs.is_empty()
                && !state.finished
                && wait_result.timed_out()
                && state.idle >= self.max_idle
            {
                state.active = state.active.saturating_sub(1);
                return;
            }
        }
    }

    fn finish(&self) {
        let mut state = self.lock();
        state.finished = true;
        let threads = mem::take(&mut state.threads);
        drop(state);

        self.wake.notify_all();

        for thread in threads {
            // A request reports its own panic.
            let _ignored = thread.join();
        }
    }
}

/// Live objects addressed by opaque ids.
pub(crate) struct Handles<T> {
    prefix: &'static str,
    next: AtomicU64,
    entries: Mutex<HashMap<String, Arc<T>>>,
}

impl<T> Handles<T> {
    fn new(prefix: &'static str) -> Self {
        return Self {
            prefix,
            next: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        };
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<T>>> {
        return self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| return poisoned.into_inner());
    }

    pub(crate) fn insert(&self, value: T) -> String {
        let id = format!(
            "{}-{}",
            self.prefix,
            self.next.fetch_add(1, Ordering::Relaxed)
        );

        self.lock().insert(id.clone(), Arc::new(value));
        return id;
    }

    pub(crate) fn get(&self, id: &str) -> Result<Arc<T>, Failure> {
        return self.lock().get(id).cloned().ok_or_else(|| {
            return Failure::invalid_params(format!("unknown or closed {} `{id}`", self.prefix));
        });
    }

    pub(crate) fn remove(&self, id: &str) -> Result<(), Failure> {
        return self.lock().remove(id).map(drop).ok_or_else(|| {
            return Failure::invalid_params(format!("unknown or closed {} `{id}`", self.prefix));
        });
    }

    fn clear(&self) {
        let entries = mem::take(&mut *self.lock());
        drop(entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::INTERNAL_ERROR;
    use std::sync::{mpsc, Barrier};
    use std::time::Instant;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self
                .0
                .lock()
                .unwrap_or_else(|poisoned| return poisoned.into_inner());
            guard.extend_from_slice(buf);
            return Ok(buf.len());
        }

        fn flush(&mut self) -> io::Result<()> {
            return Ok(());
        }
    }

    #[test]
    fn excess_idle_workers_retire_after_timeout() {
        let workers = Workers::with_limits(8, 1, Duration::from_millis(20));
        let barrier = Arc::new(Barrier::new(4));
        let (done_tx, done_rx) = mpsc::channel();

        for _ in 0..4 {
            let barrier = Arc::clone(&barrier);
            let done_tx = done_tx.clone();
            workers
                .submit(Box::new(move || {
                    barrier.wait();

                    let _ignored = done_tx.send(());
                }))
                .expect("submit within worker limit");
        }

        for _ in 0..4 {
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("worker job finishes");
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let state = workers.lock();
            if state.active == 1 && state.idle == 1 {
                break;
            }

            drop(state);

            thread::sleep(Duration::from_millis(5));
        }

        let state = workers.lock();

        assert_eq!(state.active, 1);
        assert_eq!(state.idle, 1);

        drop(state);

        workers.finish();

        assert_eq!(workers.lock().active, 0);
    }

    #[test]
    fn saturated_worker_pool_cleans_up_cancellation_and_returns_error() {
        let server = Arc::new(Server {
            terminal: OnceLock::new(),
            recordings: Handles::new("recording"),
            originals: Handles::new("original"),
            emitters: Handles::new("emitter"),
            cancellations: Mutex::new(HashMap::new()),
        });

        let registry = Arc::new(methods::registry());
        let buffer = SharedBuffer::default();
        let responder = Responder::new(buffer.clone());
        let workers = Workers::with_limits(1, 0, Duration::from_secs(30));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        workers
            .submit(Box::new(move || {
                let _ignored = started_tx.send(());
                let _ignored = release_rx.recv();
            }))
            .expect("first worker fills capacity");

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first worker started");

        let params = RawValue::from_string("{}".to_owned()).expect("raw params");
        server.dispatch(
            &registry,
            &responder,
            &workers,
            Value::from(99),
            "system.schemas".to_owned(),
            params,
        );
        assert!(server.lock_cancellations().is_empty());

        let written = {
            let guard = buffer
                .0
                .lock()
                .unwrap_or_else(|poisoned| return poisoned.into_inner());
            String::from_utf8(guard.clone()).expect("UTF-8 response")
        };
        let response: Value = serde_json::from_str(written.trim()).expect("JSON response");

        assert_eq!(response["id"], 99);
        assert_eq!(response["error"]["code"], INTERNAL_ERROR);

        let _ignored = release_tx.send(());

        workers.finish();
    }
}
