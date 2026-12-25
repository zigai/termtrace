//! Ordering between the VT's query replies and those of the outer terminal.
//!
//! An attached recording answers some queries from its VT and forwards the rest to the outer
//! terminal. Applications rely on replies arriving in query order, typically ending a probe with
//! DA1, so a VT reply that follows a forwarded query is held until the outer terminal answers a
//! DA1 of the recorder's own, sent behind that query.

use std::{
    collections::VecDeque,
    mem::take,
    time::{Duration, Instant},
};
use termtrace_model::value::ByteString;

/// Time the outer terminal is given to answer the recorder's queries.
pub const OUTER_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const FENCE: &[u8] = b"\x1b[c";
const FENCE_REPLY_PREFIX: &[u8] = b"\x1b[?";

/// A VT reply to one of the child's queries.
#[derive(Debug)]
pub(super) struct QueryReply {
    pub(super) source_event_seq: Option<u64>,
    pub(super) source_byte_offset: Option<u64>,
    pub(super) query: ByteString,
    pub(super) response: Vec<u8>,
}

/// What may now be written to the child, in order.
#[derive(Debug)]
pub(super) enum Release {
    Input(Vec<u8>),
    Reply(QueryReply),
}

struct Fence {
    deadline: Instant,
    replies: Vec<QueryReply>,
}

#[derive(Default)]
pub(super) struct ReplyFence {
    /// The outer terminal reads the mirror, replies on standard input, and has answered so far.
    enabled: bool,
    /// A query was forwarded to the outer terminal after the last fence.
    unfenced_query: bool,
    unanswered: VecDeque<Fence>,
    /// Fences that expired, whose replies must still be kept from the child.
    expired: usize,
    /// Input that may be the start of a fence reply split across reads.
    partial: Vec<u8>,
}

impl ReplyFence {
    pub(super) fn new(enabled: bool) -> Self {
        return Self {
            enabled,
            ..Self::default()
        };
    }

    /// Note that the outer terminal received a sequence it replies to.
    pub(super) fn expect_reply(&mut self) {
        self.unfenced_query = true;
    }

    /// Hold `reply` if the outer terminal may still owe an earlier one, adding any fence that
    /// needs to `mirror`. A reply that can be delivered at once is returned.
    pub(super) fn hold(&mut self, reply: QueryReply, mirror: &mut Vec<u8>) -> Option<QueryReply> {
        if !self.enabled {
            return Some(reply);
        }

        if take(&mut self.unfenced_query) {
            mirror.extend_from_slice(FENCE);
            self.unanswered.push_back(Fence {
                deadline: Instant::now() + OUTER_REPLY_TIMEOUT,
                replies: vec![reply],
            });
            return None;
        }

        let Some(fence) = self.unanswered.back_mut() else {
            return Some(reply);
        };
        fence.replies.push(reply);
        return None;
    }

    /// Remove fence replies from outer-terminal input, releasing what each one held back.
    pub(super) fn filter_input(&mut self, data: Vec<u8>) -> Vec<Release> {
        if self.unanswered.is_empty() && self.expired == 0 {
            return vec![Release::Input(data)];
        }

        let mut buffered = take(&mut self.partial);
        buffered.extend_from_slice(&data);

        let mut releases = Vec::new();
        let mut kept_from = 0;
        let mut offset = 0;
        while let Some(rest) = buffered.get(offset..)
            && !rest.is_empty()
            && (!self.unanswered.is_empty() || self.expired > 0)
        {
            match fence_reply(rest) {
                FenceReply::Complete(length) => {
                    push_input(&mut releases, buffered.get(kept_from..offset));
                    offset = offset.saturating_add(length);
                    kept_from = offset;

                    if self.expired > 0 {
                        self.expired = self.expired.saturating_sub(1);
                    } else if let Some(fence) = self.unanswered.pop_front() {
                        releases.extend(fence.replies.into_iter().map(Release::Reply));
                    }
                }
                // Only a fence still within its deadline may delay input.
                FenceReply::Partial if !self.unanswered.is_empty() => {
                    push_input(&mut releases, buffered.get(kept_from..offset));
                    self.partial = rest.to_vec();
                    return releases;
                }
                FenceReply::Partial | FenceReply::Other => offset = offset.saturating_add(1),
            }
        }

        push_input(&mut releases, buffered.get(kept_from..));
        return releases;
    }

    pub(super) fn waiting(&self) -> bool {
        return !self.unanswered.is_empty();
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        return self.unanswered.front().map(|fence| return fence.deadline);
    }

    pub(super) fn expire(&mut self, now: Instant) -> Vec<Release> {
        if self.deadline().is_none_or(|deadline| return now < deadline) {
            return Vec::new();
        }
        return self.abandon();
    }

    /// Stop waiting on the outer terminal and release everything held.
    pub(super) fn abandon(&mut self) -> Vec<Release> {
        self.enabled = false;
        self.expired = self.expired.saturating_add(self.unanswered.len());

        let mut releases = Vec::new();
        push_input(&mut releases, Some(&take(&mut self.partial)));
        releases.extend(
            take(&mut self.unanswered)
                .into_iter()
                .flat_map(|fence| return fence.replies)
                .map(Release::Reply),
        );
        return releases;
    }
}

fn push_input(releases: &mut Vec<Release>, input: Option<&[u8]>) {
    if let Some(input) = input
        && !input.is_empty()
    {
        releases.push(Release::Input(input.to_vec()));
    }
}

enum FenceReply {
    Complete(usize),
    Partial,
    Other,
}

/// Match a DA1 reply, `CSI ? Ps ; ... c`, at the start of `input`. No key encodes to it.
fn fence_reply(input: &[u8]) -> FenceReply {
    let Some(parameters) = input.strip_prefix(FENCE_REPLY_PREFIX) else {
        return if FENCE_REPLY_PREFIX.starts_with(input) {
            FenceReply::Partial
        } else {
            FenceReply::Other
        };
    };
    let end = parameters
        .iter()
        .position(|byte| return !byte.is_ascii_digit() && *byte != b';');

    return match end.and_then(|end| return parameters.get(end).map(|byte| return (end, *byte))) {
        Some((end, b'c')) => FenceReply::Complete(FENCE_REPLY_PREFIX.len() + end + 1),
        Some(_) => FenceReply::Other,
        None => FenceReply::Partial,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(response: &str) -> QueryReply {
        return QueryReply {
            source_event_seq: None,
            source_byte_offset: None,
            query: ByteString::from(b"\x1b[c".as_slice()),
            response: response.as_bytes().to_vec(),
        };
    }

    fn fenced(replies: &[&str]) -> ReplyFence {
        let mut fence = ReplyFence::new(true);
        let mut mirror = Vec::new();
        for response in replies {
            fence.expect_reply();
            assert!(fence.hold(reply(response), &mut mirror).is_none());
        }

        return fence;
    }

    /// Bytes the child receives, with replies marked by angle brackets.
    fn received(releases: Vec<Release>) -> String {
        return releases
            .into_iter()
            .map(|release| {
                return match release {
                    Release::Input(input) => String::from_utf8_lossy(&input).into_owned(),
                    Release::Reply(reply) => {
                        format!("<{}>", String::from_utf8_lossy(&reply.response))
                    }
                };
            })
            .collect();
    }

    #[test]
    fn fence_replies_split_anywhere_release_in_order_around_typed_input() {
        let input = b"a\x1b_Gi=1;OK\x1b\\\x1b[?62;22cb\x1b[6;18;9t\x1b[?1;2c\x1b[Ac";
        let expected = "a\x1b_Gi=1;OK\x1b\\<first>b\x1b[6;18;9t<second>\x1b[Ac";

        for split in 0..=input.len() {
            let mut fence = fenced(&["first", "second"]);
            let (head, tail) = input.split_at(split);
            let mut child = received(fence.filter_input(head.to_vec()));
            child.push_str(&received(fence.filter_input(tail.to_vec())));
            assert_eq!(child, expected, "split at {split}");
        }
    }

    #[test]
    fn an_expired_fence_releases_held_input_and_replies_and_stops_fencing() {
        let mut fence = fenced(&["held"]);
        assert_eq!(received(fence.filter_input(b"\x1b".to_vec())), "");
        assert!(fence.expire(Instant::now()).is_empty());

        let deadline = fence.deadline().expect("outstanding fence");
        assert_eq!(received(fence.expire(deadline)), "\x1b<held>");
        assert_eq!(received(fence.filter_input(b"\x1b".to_vec())), "\x1b");
        assert_eq!(
            received(fence.filter_input(b"x\x1b[?62cy".to_vec())),
            "xy",
            "a late fence reply must not reach the child"
        );

        fence.expect_reply();
        assert!(fence.hold(reply("next"), &mut Vec::new()).is_some());
    }
}
