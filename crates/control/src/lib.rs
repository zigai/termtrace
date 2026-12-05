//! Reaching a live Termtrace session: control transport and session-phase observation.
//!
//! This crate is the only place that decides whether a session is live, completed, or
//! neither. It links no recorder, replay engine, or renderer.

mod error;
mod phase;
mod transport;

pub use error::{Error, Result};
pub use phase::{
    is_completed, observe_phase, read_completed, recorder_identity, request_or_completed_socket,
    send_or_completed_socket, PhaseObservation, Reached,
};
pub use transport::{
    control_endpoint_is_reachable, exchange, exchange_socket, request, send_request,
    send_request_response, send_request_socket, wait_for_screen, ExchangeTiming,
};
