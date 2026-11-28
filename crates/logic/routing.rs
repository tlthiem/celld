// Copyright 2026 Deno Land Inc. Apache-2.0 license.

//! Whether a failed peer dispatch may be re-sent.
//!
//! A cell runs on exactly one node, so every other node forwards to the
//! owner. When that forward fails, celld must decide between two bad
//! options: fail the caller, or re-send and risk running the request twice.
//! The deciding fact is how far the attempt got. A connection that was never
//! established carried no request bytes, so the owner's cell is untouched and
//! a fresh attempt cannot double-apply. Every other failure — a timeout after
//! the request was written, a truncated body, a decode error — leaves the
//! outcome ambiguous: the owner may have run it and lost the reply. Re-sending
//! those would break at-most-once execution.
//!
//! The case this exists for is a burst of cold activations, where TCP
//! handshakes stall past the client's connect timeout. Those forwards never
//! reached the owner, so surfacing them to the caller is a self-inflicted
//! error.

/// How far a dispatch attempt got before it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    /// The peer answered that it no longer owns the cell. Nothing ran.
    NotOwner,
    /// The attempt ended before the application request left this node: the
    /// TCP connection was never established, or the peer tunnel that would
    /// carry the request was refused during its own handshake (a peer that
    /// is still starting or already stopping answers that handshake without
    /// the peer protocol). No request bytes reached the owner.
    NeverConnected,
    /// The request was on the wire when the attempt failed. The owner may or
    /// may not have run it.
    Ambiguous,
    /// Fork: the request was on the wire when the attempt failed, so the
    /// owner may have run it, and running it again changes nothing: the
    /// caller proved that it only reads (`crate::sql::read_only`, a KV
    /// `get` or `list`). Whether it ran is then no question the caller can
    /// ask, and the answer it lost is the answer the next owner gives.
    Repeatable,
}

impl Attempt {
    /// What a failed attempt of a call that only reads counts as. A failure
    /// that leaves the outcome open is no reason to fail such a call.
    pub fn of_read(self) -> Self {
        match self {
            Self::Ambiguous => Self::Repeatable,
            other => other,
        }
    }
}

/// What a forwarder does after one failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    /// Fail the caller: the attempt may have run, or the wait is over.
    Stop,
    /// Invalidate the route and dispatch again at once.
    Redispatch,
    /// Wait one backoff step, then invalidate the route and dispatch again.
    /// The owner did not answer at all, so the next attempt can reach a
    /// restarted owner or the node that took the cell over.
    RedispatchAfterBackoff,
    /// A reachable peer rejected this ownership generation. Wait and resolve
    /// again without another attempt on the same generation.
    WaitForOwner,
}

/// Per-request redispatch state. A stale route gets one retry per ownership
/// generation, so a route that is both stale and unreachable still
/// terminates. An attempt that never left this node is retried until the
/// operation deadline: the first retry is immediate, because a stale pooled
/// connection costs nothing to replace, and later ones are paced, because an
/// owner that is restarting or whose lease is about to expire answers only
/// after a wait.
#[derive(Debug, Default)]
pub struct Dispatcher {
    retried_not_owner: bool,
    retried_never_connected: bool,
}

impl Dispatcher {
    /// Record a failed attempt. Return `true` when the caller can safely
    /// invalidate the failed route and dispatch the request again.
    pub fn redispatch(&mut self, attempt: Attempt) -> bool {
        match attempt {
            Attempt::Ambiguous => false,
            Attempt::NotOwner if self.retried_not_owner => false,
            Attempt::NotOwner => {
                self.retried_not_owner = true;
                true
            }
            Attempt::NeverConnected | Attempt::Repeatable if self.retried_never_connected => {
                false
            }
            Attempt::NeverConnected | Attempt::Repeatable => {
                self.retried_never_connected = true;
                true
            }
        }
    }

    /// The complete policy for one failed attempt. `deadline_remaining_ms`
    /// is what is left of the operation deadline that bounds the request.
    ///
    /// Only an attempt that provably did not start, or one that provably
    /// only reads, is ever sent again, so waiting longer cannot run a
    /// handler twice with any effect. The deadline is the only
    /// bound on an unreachable owner: a node that died keeps its lease for
    /// up to one lease lifetime, and failing the caller earlier turns a
    /// restart of one second into a burst of errors.
    pub fn retry(&mut self, attempt: Attempt, deadline_remaining_ms: u64) -> Retry {
        match attempt {
            Attempt::Ambiguous => Retry::Stop,
            Attempt::NotOwner if self.redispatch(attempt) => Retry::WaitForOwner,
            Attempt::NotOwner => Retry::Stop,
            // A read that may have run waits like a call that did not
            // start: its owner is gone or going, and the next attempt
            // reaches the restarted owner or the node that took the cell.
            Attempt::NeverConnected | Attempt::Repeatable if self.redispatch(attempt) => {
                Retry::Redispatch
            }
            Attempt::NeverConnected | Attempt::Repeatable if deadline_remaining_ms > 0 => {
                Retry::RedispatchAfterBackoff
            }
            Attempt::NeverConnected | Attempt::Repeatable => Retry::Stop,
        }
    }
}
