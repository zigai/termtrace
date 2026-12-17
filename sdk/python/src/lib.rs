//! Native Python bindings for Termtrace.

#![allow(
    unsafe_code,
    clippy::single_char_lifetime_names,
    clippy::implicit_return,
    clippy::string_slice,
    clippy::absolute_paths,
    reason = "PyO3 derive and function macros generate FFI code, single-char lifetimes, and implicit returns"
)]

mod actions;
mod client;
mod control;
mod diagnostics;
mod errors;
mod evidence;
mod host;
mod input;
mod locator;
mod native;
mod original;
mod recording;
mod scenario;
mod screen;
mod session;
mod testing;
mod video;

use pyo3::prelude::*;
use pyo3_stub_gen::derive::gen_stub_pyfunction;
use std::time::Duration;
use termtrace_sdk::locator::wait_duration_from_secs;

/// Parse and validate an optional timeout in seconds, falling back to a shared default.
///
/// # Errors
///
/// Returns `ValueError` when `timeout_secs` is negative, not finite, or too large for a `Duration`.
pub(crate) fn parse_timeout(timeout_secs: Option<f64>, default: Duration) -> PyResult<Duration> {
    let Some(secs) = timeout_secs else {
        return Ok(default);
    };
    if !secs.is_finite() || secs < 0.0 {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "timeout must be a non-negative finite number",
        ));
    }
    return Duration::try_from_secs_f64(secs).map_err(|error| {
        return errors::value_error_with_context(
            format_args!("timeout {secs} is out of range"),
            &error,
        );
    });
}

/// Parse an optional control-wait duration in seconds, bounded by the shared control wait
/// maximum, falling back to `default`.
///
/// # Errors
///
/// Returns `ValueError` when `seconds` is negative, not finite, or above the bound.
pub(crate) fn parse_wait_duration(seconds: Option<f64>, default: Duration) -> PyResult<Duration> {
    return seconds.map_or(Ok(default), |seconds| {
        return wait_duration_from_secs(seconds).map_err(pyo3::exceptions::PyValueError::new_err);
    });
}

/// Returns the Termtrace core version.
#[gen_stub_pyfunction]
#[pyfunction]
fn version() -> &'static str {
    return env!("CARGO_PKG_VERSION");
}

pyo3_stub_gen::define_stub_info_gatherer!(stub_info);

/// The `_termtrace` native C-extension module.
#[pymodule]
fn _termtrace(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Classes
    m.add_class::<client::PyTermtrace>()?;
    m.add_class::<evidence::PyEvents>()?;
    m.add_class::<diagnostics::PyDiagnostics>()?;
    m.add_class::<diagnostics::PyEvidence>()?;
    m.add_class::<diagnostics::PyRegistry>()?;
    m.add_class::<diagnostics::PyTmux>()?;
    m.add_class::<diagnostics::PyInstrumentation>()?;
    m.add_class::<diagnostics::PySystem>()?;
    m.add_class::<evidence::PyOutput>()?;
    m.add_class::<native::PyNative>()?;
    m.add_class::<recording::PyRecording>()?;
    m.add_class::<original::PyOriginalRecording>()?;
    m.add_class::<session::PySession>()?;
    m.add_class::<screen::PyScreen>()?;
    m.add_class::<screen::PyFrame>()?;
    m.add_class::<screen::PyResolvedState>()?;
    m.add_class::<locator::PyCancelToken>()?;
    m.add_class::<locator::PyLocatorSpec>()?;
    m.add_class::<locator::PyLocator>()?;
    m.add_class::<locator::PyQueryResult>()?;
    m.add_class::<locator::PyScreenMatch>()?;
    m.add_class::<locator::PyLocatorWaitResult>()?;
    m.add_class::<actions::PyActionBuilder>()?;
    m.add_class::<actions::PyActionResult>()?;
    m.add_class::<control::PyPointer>()?;

    // Functions
    m.add_function(wrap_pyfunction!(version, m)?)?;

    testing::register(m)?;
    video::register(m)?;
    scenario::register(m)?;
    m.add(
        "ExpectationMismatchError",
        m.py().get_type::<errors::ExpectationMismatchError>(),
    )?;

    // Exceptions
    m.add(
        "TermtraceError",
        m.py().get_type::<errors::TermtraceError>(),
    )?;
    m.add(
        "StateGuardFailedError",
        m.py().get_type::<errors::StateGuardFailedError>(),
    )?;
    m.add("TimeoutError", m.py().get_type::<errors::TimeoutError>())?;
    m.add(
        "SessionNotFoundError",
        m.py().get_type::<errors::SessionNotFoundError>(),
    )?;
    m.add(
        "IntegrityError",
        m.py().get_type::<errors::IntegrityError>(),
    )?;
    m.add("QueryError", m.py().get_type::<errors::QueryError>())?;
    m.add(
        "LocatorTimeoutError",
        m.py().get_type::<errors::LocatorTimeoutError>(),
    )?;
    m.add(
        "CancelledError",
        m.py().get_type::<errors::CancelledError>(),
    )?;
    m.add(
        "OriginalCaptureFailedError",
        m.py().get_type::<errors::OriginalCaptureFailedError>(),
    )?;
    m.add(
        "OriginalFinalizationTimeoutError",
        m.py()
            .get_type::<errors::OriginalFinalizationTimeoutError>(),
    )?;

    return Ok(());
}
