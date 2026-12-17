use crate::failure::Failure;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use termtrace_model::error::format_error_chain;

pub(crate) const PARSE_ERROR: i64 = -32_700;
pub(crate) const INVALID_REQUEST: i64 = -32_600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32_601;
pub(crate) const INVALID_PARAMS: i64 = -32_602;
pub(crate) const INTERNAL_ERROR: i64 = -32_603;
pub(crate) const NOT_INITIALIZED: i64 = -32_002;
pub(crate) const TERMTRACE_ERROR: i64 = -32_000;
pub(crate) const CANCEL: &str = "$/cancel";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Box<RawValue>>,
}

#[derive(Serialize)]
struct Success<'line, R> {
    jsonrpc: &'static str,
    id: &'line Value,
    result: &'line R,
}

#[derive(Serialize)]
struct ErrorResponse<'line> {
    jsonrpc: &'static str,
    id: &'line Value,
    error: &'line Failure,
}

/// A complete successful response line, without its terminating newline.
pub(crate) struct Encoded(Vec<u8>);

pub(crate) fn encode<R: Serialize>(id: &Value, result: &R) -> serde_json::Result<Encoded> {
    return serde_json::to_vec(&Success {
        jsonrpc: "2.0",
        id,
        result,
    })
    .map(Encoded);
}

pub(crate) enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Box<RawValue>,
    },
    Notification {
        method: String,
        params: Box<RawValue>,
    },
}

pub(crate) fn parse(line: &str) -> Result<Incoming, (Value, Failure)> {
    // Params stay raw text, so the envelope and its id parse before any deep params are decoded,
    // and integers past the u64 range stay exact.
    let envelope: Envelope = serde_json::from_str(line).map_err(|error| {
        let message = format_error_chain(&error);
        return serde_json::from_str::<Value>(line).map_or_else(
            |_| {
                return (
                    Value::Null,
                    Failure::protocol(PARSE_ERROR, format!("invalid JSON: {message}")),
                );
            },
            |value| {
                return (
                    value.get("id").cloned().unwrap_or(Value::Null),
                    Failure::protocol(INVALID_REQUEST, format!("invalid request: {message}")),
                );
            },
        );
    })?;

    let id = envelope.id.clone().unwrap_or(Value::Null);

    if envelope.jsonrpc != "2.0" {
        return Err((
            id,
            Failure::protocol(INVALID_REQUEST, "jsonrpc must be \"2.0\"".to_owned()),
        ));
    }

    let params = match envelope.params {
        Some(params) => params,
        None => RawValue::from_string("{}".to_owned())
            .map_err(|error| return (id.clone(), Failure::internal(format_error_chain(&error))))?,
    };

    return Ok(match envelope.id {
        Some(id @ (Value::Number(_) | Value::String(_))) => Incoming::Request {
            id,
            method: envelope.method,
            params,
        },
        None => Incoming::Notification {
            method: envelope.method,
            params,
        },
        Some(id) => {
            return Err((
                id,
                Failure::protocol(INVALID_REQUEST, "id must be a number or string".to_owned()),
            ));
        }
    });
}

/// Shared line writer; one response is one line, written and flushed under the lock.
#[derive(Clone)]
pub(crate) struct Responder {
    output: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Responder {
    pub(crate) fn new(output: impl Write + Send + 'static) -> Self {
        return Self {
            output: Arc::new(Mutex::new(Box::new(output))),
        };
    }

    pub(crate) fn respond(&self, id: &Value, outcome: Result<Encoded, Failure>) -> io::Result<()> {
        let mut line = match outcome {
            Ok(Encoded(line)) => line,
            Err(failure) => serde_json::to_vec(&ErrorResponse {
                jsonrpc: "2.0",
                id,
                error: &failure,
            })
            .map_err(io::Error::other)?,
        };
        line.push(b'\n');

        let mut output = self
            .output
            .lock()
            .unwrap_or_else(|poisoned| return poisoned.into_inner());
        output.write_all(&line)?;
        return output.flush();
    }
}
