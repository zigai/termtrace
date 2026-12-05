use crate::failure::Failure;
use crate::methods::{self, Registry};
use crate::protocol::{
    self, Encoded, Incoming, Responder, CANCEL, METHOD_NOT_FOUND, NOT_INITIALIZED,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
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
            .map_err(|error| return Failure::invalid_params(error.to_string()))?;
        let terminal = params.terminal();

        if self.terminal.set(terminal).is_err() {
            return Err(Failure::plain("initialize was already called".to_owned()));
        }
        return protocol::encode(id, &methods::termtrace::InitializeResult::current())
            .map_err(|error| return Failure::internal(error.to_string()));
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
        let responder = responder.clone();
        let cancellation = WaitCancellation::default();
        let key = id.to_string();
        server
            .lock_cancellations()
            .insert(key.clone(), cancellation.clone());

        workers.submit(Box::new(move || {
            let call = Call {
                server: &server,
                cancellation,
            };

            let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                return (entry.invoke)(&call, &params, &id);
            }))
            .unwrap_or_else(|panic| {
                let reason = panic
                    .downcast_ref::<&str>()
                    .map(|text| return (*text).to_owned())
                    .or_else(|| return panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| return "method panicked".to_owned());
                return Err(Failure::internal(format!("{method} panicked: {reason}")));
            });

            server.lock_cancellations().remove(&key);

            if let Err(error) = responder.respond(&id, outcome) {
                report_write_failure(&error);
            }
        }));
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

// Each request gets a worker of its own: an idle one when available, otherwise a new one, so a
// blocking call never delays another, including the cancellation it waits for.
struct Workers {
    state: Mutex<WorkerState>,
    wake: Condvar,
}

#[derive(Default)]
struct WorkerState {
    jobs: VecDeque<Job>,
    // Never more than the workers waiting, so a queued job always has a worker coming for it.
    idle: usize,
    finished: bool,
    threads: Vec<JoinHandle<()>>,
}

impl Workers {
    fn new() -> Arc<Self> {
        return Arc::new(Self {
            state: Mutex::new(WorkerState::default()),
            wake: Condvar::new(),
        });
    }

    fn lock(&self) -> MutexGuard<'_, WorkerState> {
        return self
            .state
            .lock()
            .unwrap_or_else(|poisoned| return poisoned.into_inner());
    }

    fn submit(self: &Arc<Self>, job: Job) {
        let mut state = self.lock();
        state.jobs.push_back(job);

        if state.idle > 0 {
            state.idle = state.idle.saturating_sub(1);
            drop(state);

            self.wake.notify_one();

            return;
        }

        let workers = Arc::clone(self);
        state.threads.retain(|thread| return !thread.is_finished());
        state.threads.push(thread::spawn(move || workers.work()));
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
                return;
            }

            state.idle = state.idle.saturating_add(1);
            state = self
                .wake
                .wait_while(state, |state| {
                    return state.jobs.is_empty() && !state.finished;
                })
                .unwrap_or_else(|poisoned| return poisoned.into_inner());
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
