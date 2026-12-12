// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Waits that took too long, counted and named.
//!
//! A forwarded call can wait in three places: for the route (the core parks
//! a request while its cell is in a transition), for the tunnel to the owner
//! (a connection and two handshakes), and for the owner's answer. None of
//! them logged anything while it waited, so a call that a client gave up on
//! left one line: the client closed the connection. Each wait that passes
//! [`SLOW`] now logs one warning that names the wait and its reason, and
//! counts in `/state` under `waits`.

use std::sync::atomic::{AtomicU64, Ordering};

/// A wait this long is reported.
pub const SLOW: std::time::Duration = std::time::Duration::from_secs(1);

/// Requests that waited more than [`SLOW`] for a route from the core.
pub static ROUTE_SLOW: AtomicU64 = AtomicU64::new(0);
/// Tunnel establishments that took more than [`SLOW`].
pub static TUNNEL_SLOW: AtomicU64 = AtomicU64::new(0);
/// Tunnel establishments abandoned at the establishment deadline. The call
/// did not start, so it was dispatched again.
pub static TUNNEL_TIMED_OUT: AtomicU64 = AtomicU64::new(0);
/// Forwarded calls whose owner took more than [`SLOW`] to answer.
pub static OWNER_SLOW: AtomicU64 = AtomicU64::new(0);
/// Read-only calls sent again after their owner was lost in flight.
pub static READS_RESENT: AtomicU64 = AtomicU64::new(0);
/// Tunnels established to peers.
pub static TUNNELS_ESTABLISHED: AtomicU64 = AtomicU64::new(0);
/// Idle tunnels asked whether their path still works before a call.
pub static TUNNEL_PROBES: AtomicU64 = AtomicU64::new(0);
/// Idle tunnels dropped because the probe got no answer.
pub static TUNNEL_PROBES_FAILED: AtomicU64 = AtomicU64::new(0);

/// Worker requests that waited more than [`SLOW`] with no operation of their
/// own outstanding: only another request of the isolate could answer them.
pub static HANDLER_IDLE_SLOW: AtomicU64 = AtomicU64::new(0);
/// Worker requests failed after `CELLD_HANDLER_IDLE_MS` in that state.
pub static HANDLER_IDLE_EXPIRED: AtomicU64 = AtomicU64::new(0);
/// Cancelled Worker requests whose outstanding operations went to a request
/// of the isolate that awaited a promise only another request could settle.
pub static HANDLER_ORPHANS_HANDED: AtomicU64 = AtomicU64::new(0);
/// Local answers that waited more than [`SLOW`] at the output gate for the
/// durability proof of the write they reveal.
pub static GATE_SLOW: AtomicU64 = AtomicU64::new(0);
/// Forwarded calls that waited more than [`SLOW`] for a route that a
/// reachable peer had refused: the owner record still named that peer.
pub static OWNER_WAIT_SLOW: AtomicU64 = AtomicU64::new(0);

/// Public requests with no response head after the operation deadline.
pub static PUBLIC_SLOW: AtomicU64 = AtomicU64::new(0);

/// The `waits` object of `/state`.
pub fn state_json() -> serde_json::Value {
    serde_json::json!({
        "route_over_1s": ROUTE_SLOW.load(Ordering::Relaxed),
        "tunnel_over_1s": TUNNEL_SLOW.load(Ordering::Relaxed),
        "tunnel_timed_out": TUNNEL_TIMED_OUT.load(Ordering::Relaxed),
        "owner_answer_over_1s": OWNER_SLOW.load(Ordering::Relaxed),
        "reads_resent": READS_RESENT.load(Ordering::Relaxed),
        "tunnels_established": TUNNELS_ESTABLISHED.load(Ordering::Relaxed),
        "tunnel_probes": TUNNEL_PROBES.load(Ordering::Relaxed),
        "tunnel_probes_failed": TUNNEL_PROBES_FAILED.load(Ordering::Relaxed),
        "handler_idle_over_1s": HANDLER_IDLE_SLOW.load(Ordering::Relaxed),
        "handler_idle_expired": HANDLER_IDLE_EXPIRED.load(Ordering::Relaxed),
        "handler_ops_handed": HANDLER_ORPHANS_HANDED.load(Ordering::Relaxed),
        "gate_over_1s": GATE_SLOW.load(Ordering::Relaxed),
        "owner_wait_over_1s": OWNER_WAIT_SLOW.load(Ordering::Relaxed),
        "public_over_deadline": PUBLIC_SLOW.load(Ordering::Relaxed),
    })
}

pub fn count(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}
