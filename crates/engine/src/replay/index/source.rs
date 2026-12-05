use super::super::invalid_replay;
use crate::{Error, Result};
use std::{borrow::Cow, iter::from_fn, path::Path};
#[cfg(test)]
use termtrace_evidence::event_log::EventLog;
use termtrace_evidence::event_log::{EventLogCursor, EventLogSummary};
use termtrace_model::execution::event::{EventLogHeader, EventLogPosition, EventRecord};

pub(super) type Records<'source> =
    Box<dyn Iterator<Item = Result<Cow<'source, EventRecord>>> + 'source>;
type PositionedRecord<'source> = (Cow<'source, EventRecord>, Option<EventLogPosition>);
pub(super) type PositionedRecords<'source> =
    Box<dyn Iterator<Item = Result<PositionedRecord<'source>>> + 'source>;

pub(super) enum IndexSource<'source> {
    #[cfg(test)]
    Memory(&'source EventLog),
    File(&'source Path, &'source FileBoundary),
}

// The validated end of a file source: every pass stops exactly there.
pub(super) struct FileBoundary {
    pub(super) header: EventLogHeader,
    pub(super) event_count: u64,
    pub(super) final_hash: Option<String>,
}

impl FileBoundary {
    pub(super) fn of(summary: &EventLogSummary) -> Self {
        return Self {
            header: summary.header.clone(),
            event_count: summary.event_count,
            final_hash: summary
                .terminal
                .as_ref()
                .map(|record| return record.hash.clone()),
        };
    }
}

impl IndexSource<'_> {
    pub(super) fn header(&self) -> &EventLogHeader {
        return match self {
            #[cfg(test)]
            Self::Memory(log) => &log.header,
            Self::File(_, boundary) => &boundary.header,
        };
    }

    pub(super) fn final_hash(&self) -> Option<&str> {
        return match self {
            #[cfg(test)]
            Self::Memory(log) => log.events.last().map(|record| return record.hash.as_str()),
            Self::File(_, boundary) => boundary.final_hash.as_deref(),
        };
    }

    pub(super) fn records(&self) -> Result<Records<'_>> {
        return Ok(Box::new(
            self.positioned_records()?
                .map(|record| return record.map(|(record, _)| return record)),
        ));
    }

    /// Each pass must end at the same validated prefix, even while the live file grows.
    /// File records carry the log position just before them.
    pub(super) fn positioned_records(&self) -> Result<PositionedRecords<'_>> {
        match self {
            #[cfg(test)]
            Self::Memory(log) => {
                return Ok(Box::new(
                    log.events
                        .iter()
                        .map(|record| return Ok((Cow::Borrowed(record), None))),
                ));
            }
            Self::File(path, boundary) => {
                let mut cursor = EventLogCursor::open(path)?;

                if cursor.header() != &boundary.header {
                    return Err(invalid_replay("index source header changed"));
                }

                let mut read = 0_u64;
                let mut finished = false;

                return Ok(Box::new(from_fn(move || {
                    if finished {
                        return None;
                    }

                    if read == boundary.event_count {
                        finished = true;
                        let validation = boundary.final_hash.as_ref().map_or_else(
                            || return cursor.validate_source_identity(),
                            |hash| return cursor.validate_boundary(boundary.event_count, hash),
                        );
                        return validation.err().map(|error| return Err(Error::from(error)));
                    }

                    let position = cursor.position();

                    match cursor.next_record() {
                        Ok(Some(record)) => {
                            read += 1;

                            return Some(Ok((Cow::Owned(record), Some(position))));
                        }
                        Ok(None) => {
                            finished = true;

                            return Some(Err(invalid_replay(
                                "index source ended before its validated boundary",
                            )));
                        }
                        Err(error) => {
                            finished = true;

                            return Some(Err(Error::from(error)));
                        }
                    }
                })));
            }
        }
    }
}
