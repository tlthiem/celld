// Fork addition (tlthiem/celld). Apache-2.0 license.

//! The peer listener: the fleet-authenticated peer routes over TLS 1.3, on
//! an address that may be public.
//!
//! What a stranger can do here is bounded before any route runs:
//!
//! - A connection takes a slot from a fixed pool, and one address takes a
//!   fixed share of it. A connection past either bound is closed at once.
//! - The slot is held until the first request on the connection proves the
//!   fleet secret, and for [`UNAUTHENTICATED_DEADLINE`] at most. The TLS
//!   handshake, the request head and the signature check all happen inside
//!   that time.
//! - A request is authenticated from its head. No body byte is read and no
//!   route runs for a request that fails, and the answer is a fixed small
//!   response on a connection that then closes.
//! - Only the peer routes exist. The operator API (`/state`, `/shutdown`,
//!   `/do/`, `/cell/`, `/evict/`, `/reload`, `/rebalance/`) is not here: an
//!   unknown path answers 404 without a route lookup beyond the list below.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hyper::body::Incoming;
use hyper::Request;
use hyper::StatusCode;

use super::*;

/// Connections that have not yet proven the fleet secret, in total.
const UNAUTHENTICATED_CONNECTIONS: usize = 256;
/// The share of that pool one remote address can hold. A site behind one
/// address has a handful of nodes, and each opens one connection for every
/// call that is in flight to a peer, so a burst of calls after a restart
/// brings a burst of handshakes. A connection that is closed here was never
/// established, and the dialer sends its call again.
const UNAUTHENTICATED_PER_ADDRESS: usize = 64;
/// From accept to the first authenticated request.
pub(crate) const UNAUTHENTICATED_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
/// The request head limit on this listener. A signed peer request head is
/// under 1 KiB.
pub(crate) const MAX_HEAD_BYTES: usize = 64 * 1024;

static UNAUTHENTICATED: AtomicUsize = AtomicUsize::new(0);
static PER_ADDRESS: Mutex<Option<HashMap<IpAddr, usize>>> = Mutex::new(None);

/// One connection's standing on the peer listener: a slot in the
/// unauthenticated pool until its first request proves the fleet secret.
pub(crate) struct PeerGate {
    address: IpAddr,
    authenticated: AtomicBool,
    released: AtomicBool,
    proven: tokio::sync::Notify,
}

impl PeerGate {
    /// Take a slot for a new connection from `address`, or refuse it.
    pub(crate) fn admit(address: IpAddr) -> Option<Arc<Self>> {
        let mut per_address = PER_ADDRESS.lock().unwrap();
        let per_address = per_address.get_or_insert_with(HashMap::new);
        let held = per_address.get(&address).copied().unwrap_or(0);
        if UNAUTHENTICATED.load(Ordering::SeqCst) >= UNAUTHENTICATED_CONNECTIONS
            || held >= UNAUTHENTICATED_PER_ADDRESS
        {
            celld::mesh::CONNECTIONS_SHED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        UNAUTHENTICATED.fetch_add(1, Ordering::SeqCst);
        per_address.insert(address, held + 1);
        Some(Arc::new(Self {
            address,
            authenticated: AtomicBool::new(false),
            released: AtomicBool::new(false),
            proven: tokio::sync::Notify::new(),
        }))
    }

    fn release(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        UNAUTHENTICATED.fetch_sub(1, Ordering::SeqCst);
        let mut per_address = PER_ADDRESS.lock().unwrap();
        if let Some(per_address) = per_address.as_mut() {
            match per_address.get_mut(&self.address) {
                Some(held) if *held > 1 => *held -= 1,
                _ => {
                    per_address.remove(&self.address);
                }
            }
        }
    }

    fn mark_authenticated(&self) {
        if !self.authenticated.swap(true, Ordering::SeqCst) {
            self.release();
            self.proven.notify_waiters();
        }
    }

    /// Resolves when the connection has gone the whole deadline without an
    /// authenticated request. Never resolves for a connection that has one.
    pub(crate) async fn unauthenticated_too_long(&self) {
        let proven = self.proven.notified();
        tokio::pin!(proven);
        // Register before the check, so a proof between the two is seen.
        proven.as_mut().enable();
        if self.authenticated.load(Ordering::SeqCst)
            || tokio::time::timeout(UNAUTHENTICATED_DEADLINE, proven)
                .await
                .is_ok()
        {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for PeerGate {
    fn drop(&mut self) {
        self.release();
    }
}

/// When the peer listener may accept again after an accept failed. The
/// listener can face the internet, so a failure can have a cause that a
/// stranger controls, such as a connection that is reset before the accept or
/// descriptor exhaustion. The wait is part of the accept future: the loop
/// that selects over it keeps serving everything else.
#[derive(Default)]
pub(crate) struct AcceptPace {
    retry_at: Option<tokio::time::Instant>,
    failures: u32,
}

impl AcceptPace {
    const FIRST_WAIT: std::time::Duration = std::time::Duration::from_millis(10);
    const LONGEST_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// Accept on `listener`, after the wait a previous failure asked for.
    /// Without a listener this never resolves.
    pub(crate) async fn accept(
        &self,
        listener: Option<&tokio::net::TcpListener>,
    ) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
        let Some(listener) = listener else {
            return std::future::pending().await;
        };
        if let Some(retry_at) = self.retry_at {
            tokio::time::sleep_until(retry_at).await;
        }
        listener.accept().await
    }

    /// Record the outcome of one accept.
    pub(crate) fn settled(&mut self, failed: Option<&std::io::Error>) {
        let Some(error) = failed else {
            self.retry_at = None;
            self.failures = 0;
            return;
        };
        let wait = Self::FIRST_WAIT
            .saturating_mul(1 << self.failures.min(7))
            .min(Self::LONGEST_WAIT);
        if self.failures == 0 {
            tracing::warn!(
                event = "peer_accept_failed",
                %error,
                "could not accept a peer listener connection; retrying"
            );
        }
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(tokio::time::Instant::now() + wait);
    }
}

/// Whether `path` is a route of the peer listener. Every one of them
/// verifies the fleet HMAC itself; this list is what keeps the operator API
/// off the listener.
fn is_peer_route(path: &str) -> bool {
    matches!(path, "/peer/probe" | "/peer/handoff" | "/peer/tunnel")
        || path.starts_with("/peer/log/")
        || path.starts_with("/peer/abort/")
        || path.starts_with("/runtime/")
}

fn closing(mut reply: HttpReply) -> HttpReply {
    reply.headers_mut().insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("close"),
    );
    reply
}

/// One request on the peer listener. `recovery` is the startup phase before
/// this node holds a lease: only the follower seal and tail requests run
/// then, as on the internal listener.
pub(crate) async fn handle_peer(
    request: Request<Incoming>,
    app: AppHandle,
    recovery: bool,
    gate: Arc<PeerGate>,
) -> Result<HttpReply, Infallible> {
    let path = request.uri().path().to_string();
    if !is_peer_route(&path) {
        celld::mesh::UNAUTHENTICATED.fetch_add(1, Ordering::Relaxed);
        return Ok(closing(response(
            StatusCode::NOT_FOUND,
            "{\"error\":\"not_found\"}",
        )));
    }
    let path_and_query = request
        .uri()
        .path_and_query()
        .map_or_else(|| path.clone(), ToString::to_string);
    if let Err(error) =
        app.peer_auth
            .authenticate_head(request.method(), &path_and_query, request.headers())
    {
        // The body is not read. The answer names no reason beyond the
        // status the internal listener gives for the same failure.
        celld::mesh::UNAUTHENTICATED.fetch_add(1, Ordering::Relaxed);
        return Ok(closing(peer_response(response(
            error.status(),
            error.message(),
        ))));
    }
    gate.mark_authenticated();
    if recovery {
        return Ok(match path.as_str() {
            "/peer/log/seal" | "/peer/log/tail" => internal_log(request, app, path).await,
            _ => response(
                StatusCode::SERVICE_UNAVAILABLE,
                "predecessor recovery in progress",
            ),
        });
    }
    let draining = app.is_draining();
    let mut result = match path.as_str() {
        "/peer/probe" => internal_probe(request, app).await,
        "/peer/handoff" => internal_handoff(request, app).await,
        _ if path.starts_with("/peer/log/") => internal_log(request, app, path.clone()).await,
        _ if app.runtime.is_none() => response(StatusCode::NOT_FOUND, "{\"error\":\"not_found\"}"),
        _ if path.starts_with("/peer/abort/") => internal_abort(request, app, path).await,
        "/peer/tunnel" if peer_tunnel::is_tunnel_request(&request) => {
            peer_tunnel::accept(request, app)
        }
        "/peer/tunnel" => peer_response(response(
            StatusCode::BAD_REQUEST,
            "tunnel establishment must upgrade",
        )),
        _ => internal_runtime(request, app, &path).await,
    };
    // The same rule the internal listener applies to its replies while the
    // node drains: an upgrade keeps its connection, everything else closes.
    if draining && result.status() != StatusCode::SWITCHING_PROTOCOLS {
        result = closing(result);
    }
    Ok(result)
}
