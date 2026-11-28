// Copyright 2026 Deno Land Inc. All rights reserved.

//! The peer tunnel: an upgraded stream per peer, plain HTTP inside.
//!
//! Establishment is an h1 upgrade on `/peer/tunnel` — CONNECT semantics with Upgrade
//! mechanics, because CONNECT's authority-form target fits this use badly.
//! After the 101 the connection is an opaque duplex stream, and app requests
//! cross as literal HTTP driven by hyper on both ends: the hop never
//! interprets the inner bytes, so the headers the cell must receive
//! byte-faithful (`Host`, `Content-Length`, `Upgrade`) are data here, not
//! metadata. Per-call control (scope, cell name, request id, capacity
//! handoff) rides `x-cells-*` headers on the inner request; node A overwrites
//! and node B strips them, so the reserved names cannot be smuggled by an
//! application in either direction.
//!
//! Idle tunnels are pooled per peer and reused for sequential calls — plain
//! h1 keep-alive inside the tunnel, never multiplexing. Without reuse every
//! call is a fresh TCP connection, and a loopback-speed caller saturates the
//! whole ephemeral-port range into TIME_WAIT within seconds (~1k calls/s is
//! the hard OS ceiling), which the pooled transport this replaces never hit.

use std::collections::HashMap;
use std::convert::Infallible;

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::TryStreamExt;
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper_util::rt::TokioIo;

use super::*;
use celld::js::HttpChunkStream;

pub(crate) const TUNNEL_PROTOCOL: &str = "celld-tunnel";
pub(crate) const TUNNEL_VERSION: &str = "5";
pub(crate) const VERSION_HEADER: &str = "x-cells-tunnel-version";
pub(crate) const KIND_HEADER: &str = "x-cells-tunnel-kind";
pub(crate) const SCOPE_HEADER: &str = "x-cells-scope";
pub(crate) const NAME_HEADER: &str = "x-cells-do-name";
pub(crate) const REQUEST_ID_HEADER: &str = "x-cells-request-id";
pub(crate) const HANDOFF_HEADER: &str = "x-cells-capacity-handoff";

/// The inner headers node A owns. A overwrites them on the way in and B
/// strips them on the way out, so an application header with a reserved name
/// is dropped rather than obeyed.
const CONTROL_HEADERS: [&str; 4] = [SCOPE_HEADER, NAME_HEADER, REQUEST_ID_HEADER, HANDOFF_HEADER];

enum TunnelKind {
    Do,
    Rpc,
}

/// The control fields of one tunneled call, carried as inner-request headers
/// so one tunnel can serve calls for any cell.
pub(crate) struct TunnelControl {
    pub(crate) scope: String,
    pub(crate) name: Option<String>,
    pub(crate) request_id: Option<celld::js::RequestId>,
    pub(crate) capacity_handoff: bool,
}

pub(crate) fn is_tunnel_request(request: &Request<Incoming>) -> bool {
    request
        .headers()
        .get(hyper::header::UPGRADE)
        .is_some_and(|value| value.as_bytes() == TUNNEL_PROTOCOL.as_bytes())
}

/// Node B: answer a tunnel establishment on `/peer/tunnel` with a 101 and serve the
/// inner connection until the peer closes it.
///
/// The establishment carries the fleet HMAC and nothing after it does. The
/// signature gates who can open a tunnel — the inner calls it then carries
/// are cell dispatches, and a reserved-class dispatch must demand the fleet
/// secret on every path the way `/runtime/` does. The signature does not
/// authenticate the bytes after the 101 and does not encrypt anything; the
/// private network remains the boundary for both.
pub(crate) fn accept(mut request: Request<Incoming>, app: AppHandle) -> HttpReply {
    let path_and_query = request
        .uri()
        .path_and_query()
        .map_or_else(|| request.uri().path().to_string(), ToString::to_string);
    if let Err(error) = app.peer_auth.verify(
        request.method(),
        &path_and_query,
        request.headers(),
        b"",
        app.peer_auth.source(),
    ) {
        let mut denied = response(error.status(), error.message());
        // A wrong target means the dialer holds a stale lease for this
        // address; the stale marker lets its redispatch invalidate the
        // route instead of retrying the same dead name.
        if matches!(error, peer_auth::VerifyError::WrongTarget) {
            denied.headers_mut().insert(
                hyper::header::HeaderName::from_static(STALE_ROUTE_HEADER),
                hyper::header::HeaderValue::from_static(STALE_ROUTE_VALUE),
            );
        }
        return peer_response(denied);
    }
    let headers = request.headers();
    if headers
        .get(VERSION_HEADER)
        .is_none_or(|value| value.as_bytes() != TUNNEL_VERSION.as_bytes())
    {
        return peer_response(response(
            StatusCode::UPGRADE_REQUIRED,
            "peer tunnel version is incompatible",
        ));
    }
    let kind = match headers
        .get(KIND_HEADER)
        .map(hyper::header::HeaderValue::as_bytes)
    {
        Some(b"do") => TunnelKind::Do,
        Some(b"rpc") => TunnelKind::Rpc,
        _ => {
            return peer_response(response(StatusCode::BAD_REQUEST, "unknown tunnel kind"));
        }
    };
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let upgraded = match upgrade.await {
            Ok(upgraded) => upgraded,
            Err(_) => return,
        };
        match kind {
            TunnelKind::Do => serve_do(upgraded, app).await,
            TunnelKind::Rpc => serve_rpc(upgraded, app).await,
        }
    });
    let mut reply = response(StatusCode::SWITCHING_PROTOCOLS, "");
    reply.headers_mut().insert(
        hyper::header::UPGRADE,
        hyper::header::HeaderValue::from_static(TUNNEL_PROTOCOL),
    );
    reply.headers_mut().insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("upgrade"),
    );
    reply.headers_mut().insert(
        hyper::header::HeaderName::from_static(VERSION_HEADER),
        hyper::header::HeaderValue::from_static(TUNNEL_VERSION),
    );
    peer_response(reply)
}

/// One inner request, one call: parse the app request hyper already framed,
/// dispatch it exactly as the enveloped path did, and let the reply stream
/// back as an ordinary HTTP response. The connection serves calls until the
/// peer closes it or an inner upgrade consumes it.
async fn serve_do(upgraded: hyper::upgrade::Upgraded, app: AppHandle) {
    let service = service_fn(move |mut inner: Request<Incoming>| {
        let app = app.clone();
        async move {
            let Some(scope) = inner
                .headers()
                .get(SCOPE_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .filter(|scope| celld_logic::cell::valid_cell_scope(scope))
            else {
                return Ok::<_, Infallible>(peer_response(malformed_scope()));
            };
            let control = TunnelControl {
                scope,
                name: inner
                    .headers()
                    .get(NAME_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string),
                request_id: inner
                    .headers()
                    .get(REQUEST_ID_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(celld::js::parse_request_id),
                capacity_handoff: inner.headers().get(HANDOFF_HEADER).is_some(),
            };
            // A tunneled upgrade is the client's own handshake, so the
            // owner answers it directly: fastwebsockets computes the 101
            // for the client's key, and the inner connection becomes the
            // socket the cell speaks — the same machinery a locally
            // connected client gets.
            let client_upgrade = if fastwebsockets::upgrade::is_upgrade_request(&inner) {
                match fastwebsockets::upgrade::upgrade(&mut inner) {
                    Ok(pair) => Some(pair),
                    Err(error) => {
                        return Ok(peer_response(response(
                            StatusCode::BAD_REQUEST,
                            format!("tunneled upgrade: {error}"),
                        )));
                    }
                }
            } else {
                None
            };
            let (parts, body) = inner.into_parts();
            let headers = parts
                .headers
                .iter()
                .filter(|(name, _)| !CONTROL_HEADERS.contains(&name.as_str()))
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.as_str().to_string(), value.to_string()))
                })
                .collect();
            // Streaming by construction: the inner body is handed to the
            // isolate as a stream whatever its size, bounded the way the
            // enveloped path bounded its frame.
            let limited = http_body_util::Limited::new(body, MAX_PEER_FORWARD_BODY_BYTES);
            let chunks: HttpChunkStream = Box::pin(
                http_body_util::BodyStream::new(limited)
                    .try_filter_map(|frame| async move { Ok(frame.into_data().ok()) })
                    .map_ok(|data: Bytes| data.to_vec())
                    .map_err(|error| error.to_string()),
            );
            let stream_id = match celld::js::register_body_stream(chunks) {
                Ok(stream_id) => stream_id,
                Err(error) => {
                    return Ok(peer_response(response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("request body stream: {error}"),
                    )));
                }
            };
            let body = celld::js::RequestBody::Stream(stream_id);
            let fetch = ForwardedFetch {
                name: control.name,
                url: parts.uri.to_string(),
                method: parts.method.to_string(),
                headers,
                request_id: control.request_id,
                capacity_handoff: control.capacity_handoff,
            };
            let outcome = dispatch_forwarded_fetch(app.clone(), control.scope, fetch, body).await;
            let (target, worker_headers) = match outcome {
                ForwardedFetchOutcome::Reply(reply) => return Ok(reply),
                ForwardedFetchOutcome::WebSocket { target, headers } => (target, headers),
            };
            let Some((accept, upgrade)) = client_upgrade else {
                // `dispatch_forwarded_fetch` refuses a request without
                // `Upgrade: websocket`, so this branch sees only a request
                // that names the upgrade but is not a valid handshake. The
                // socket is registered with the core by now, and the refusal
                // must release it.
                let refusal = super::websocket::refuse_websocket_without_upgrade(
                    &app,
                    HttpResponseWebSocket::Cell(target),
                )
                .await;
                return Ok(peer_response(refusal));
            };
            // The cell accepted: hand the inner stream to the same socket
            // task a local client gets, and answer with the real 101. The
            // Worker's application headers ride along; the sidecars and
            // the hop framing die here.
            tokio::spawn(async move {
                match upgrade.await {
                    Ok(socket) => super::websocket::websocket_task(app, target, socket).await,
                    Err(error) => {
                        eprintln!("celld tunneled upgrade failed: {error}");
                    }
                }
            });
            let (accept_parts, _) = accept.into_parts();
            let mut answer = Response::from_parts(
                accept_parts,
                BodyExt::boxed_unsync(http_body_util::Empty::new().map_err(|never| match never {})),
            );
            for (name, value) in &worker_headers {
                let lowered = name.to_ascii_lowercase();
                if lowered == "content-length"
                    || lowered == "upgrade"
                    || lowered == "connection"
                    || lowered == "sec-websocket-accept"
                {
                    continue;
                }
                let Ok(name) = hyper::header::HeaderName::from_bytes(name.as_bytes()) else {
                    continue;
                };
                let Ok(value) = hyper::header::HeaderValue::from_str(value) else {
                    continue;
                };
                answer.headers_mut().append(name, value);
            }
            Ok(peer_response(answer))
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(upgraded, service)
        .with_upgrades()
        .await;
}

type TunnelSender = hyper::client::conn::http1::SendRequest<TunnelBody>;

/// The peer rejected the outer tunnel before an application request crossed
/// it. This is a definite stale route, so the caller can refresh ownership
/// without risking a duplicate handler invocation.
#[derive(Debug)]
pub(crate) struct StaleTunnelRoute;

impl std::fmt::Display for StaleTunnelRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("peer rejected the stale tunnel route")
    }
}

impl std::error::Error for StaleTunnelRoute {}

/// The tunnel that would have carried the request was not established, and
/// no pooled tunnel was tried first, so no application request left this
/// node. A peer that is starting (it serves only log recovery) or stopping
/// answers the establishment without the peer protocol header; the caller
/// can wait and dispatch again without risking a second handler invocation.
#[derive(Debug)]
pub(crate) struct TunnelNotEstablished;

impl std::fmt::Display for TunnelNotEstablished {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("peer tunnel was not established")
    }
}

impl std::error::Error for TunnelNotEstablished {}

/// Who node A dials and how it proves itself. One borrow carries the
/// client, the fleet key, and the routed peer's address and name through
/// an attempt.
pub(crate) struct Peer<'a> {
    pub(crate) http: &'a reqwest::Client,
    pub(crate) auth: &'a PeerAuth,
    pub(crate) addr: &'a str,
    pub(crate) node: &'a str,
}

/// Idle tunnels per (peer, kind). A sender goes back only after its response
/// body reaches a clean end, so active replies do not consume the idle bound.
/// A dropped or poisoned connection reports `is_closed` and is purged on scan.
static TUNNELS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Vec<IdleTunnel>>>> =
    std::sync::OnceLock::new();
/// An idle tunnel and the moment it went idle.
type IdleTunnel = (TunnelSender, Instant);
/// Completed idle tunnels count against this bound. Active calls own their
/// senders outside the pool, so concurrency cannot evict a reusable tunnel.
const TUNNEL_POOL_CAP: usize = 64;

/// Take an idle tunnel, the most recently used first, with the time it has
/// been idle.
fn checkout(key: &str) -> Option<(TunnelSender, std::time::Duration)> {
    let mut pool = TUNNELS.get_or_init(Default::default).lock().unwrap();
    let senders = pool.get_mut(key)?;
    senders.retain(|(sender, _)| !sender.is_closed());
    let index = senders.iter().rposition(|(sender, _)| sender.is_ready())?;
    let (sender, parked) = senders.remove(index);
    Some((sender, parked.elapsed()))
}

/// Drop the tunnels of `key` that have been idle long enough to need a
/// probe.
fn discard_idle(key: &str) {
    let mut pool = TUNNELS.get_or_init(Default::default).lock().unwrap();
    if let Some(senders) = pool.get_mut(key) {
        senders.retain(|(_, parked)| parked.elapsed() < TUNNEL_PROBE_IDLE);
    }
}

fn park(key: &str, sender: TunnelSender) {
    let mut pool = TUNNELS.get_or_init(Default::default).lock().unwrap();
    let senders = pool.entry(key.to_string()).or_default();
    if senders.len() < TUNNEL_POOL_CAP {
        senders.push((sender, Instant::now()));
    }
}

/// Fork: a tunnel that sat idle this long is probed before it carries a
/// call.
///
/// A pooled tunnel is a TCP connection through whatever sits between two
/// datacenters: an ingress that routes by server name, a NAT, a firewall
/// that keeps state. Any of them can forget an idle connection, or lose it
/// in a restart, without a reset in either direction. The tunnel then looks
/// open. A call written into it is never answered, nothing times out, and
/// the caller waits until its own client gives up; the next call takes
/// another tunnel and is answered at once. The call cannot be sent again
/// after that wait, because nothing proves that the owner did not run it.
///
/// So the question is asked before the call: a request with no cell scope,
/// which the owner's tunnel service refuses from its head without a
/// dispatch (every release answers it, back to v0.6.3). An answer proves
/// that the path works. Silence for [`TUNNEL_PROBE_DEADLINE`] drops the
/// tunnel, and the call goes to a new one. No application request has left
/// this node at that point.
///
/// A tunnel used within the last [`TUNNEL_PROBE_IDLE`] is not probed: its
/// last answer is the proof. The probe costs one round trip, so a steady
/// stream of calls pays nothing.
const TUNNEL_PROBE_IDLE: std::time::Duration = std::time::Duration::from_secs(2);
const TUNNEL_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

/// Ask an idle tunnel whether its path still works. Returns the tunnel when
/// the owner answered and the tunnel can carry the next request.
async fn probe(
    mut sender: TunnelSender,
    watch: &AnswerWatch<'_>,
    idle: std::time::Duration,
) -> Option<TunnelSender> {
    let started = Instant::now();
    let request = Request::builder()
        .method("OPTIONS")
        .uri("/")
        .body(full_body(Bytes::new()))
        .ok()?;
    let answered = tokio::time::timeout(TUNNEL_PROBE_DEADLINE, async {
        let response = sender.send_request(request).await.ok()?;
        // The body must be read to its end, or the tunnel cannot carry
        // another request.
        http_body_util::Limited::new(response.into_body(), 4096)
            .collect()
            .await
            .ok()?;
        sender.ready().await.ok()
    })
    .await;
    celld::waits::count(&celld::waits::TUNNEL_PROBES);
    match answered {
        Ok(Some(())) => Some(sender),
        outcome => {
            celld::waits::count(&celld::waits::TUNNEL_PROBES_FAILED);
            tracing::warn!(
                event = "peer_tunnel_dead",
                peer = watch.peer,
                kind = watch.kind,
                scope = watch.scope,
                idle_ms = idle.as_millis() as u64,
                waited_ms = started.elapsed().as_millis() as u64,
                cause = if outcome.is_err() { "no answer" } else { "failed" },
                "an idle tunnel did not answer a probe; the call takes a new tunnel"
            );
            None
        }
    }
}

/// Establish a fresh tunnel to `addr` and hand back its inner h1 client.
/// The establishment is a bodiless GET, so the fleet HMAC signs it whole —
/// the one signature every call on this tunnel then rides.
async fn establish(peer: &Peer<'_>, kind: &'static str) -> anyhow::Result<TunnelSender> {
    let request = peer
        .http
        .get(celld::mesh::url(peer.node, peer.addr, "/peer/tunnel"))
        .header(reqwest::header::UPGRADE, TUNNEL_PROTOCOL)
        .header(reqwest::header::CONNECTION, "upgrade")
        .header(VERSION_HEADER, TUNNEL_VERSION)
        .header(KIND_HEADER, kind)
        .header(
            peer_auth::RESPONSE_VERSION_HEADER,
            peer_auth::PROTOCOL_VERSION_TEXT,
        );
    let response = peer
        .auth
        .sign(request, "GET", "/peer/tunnel", b"", peer.node)?
        .send()
        .await?;
    peer_auth::validate_response(response.headers())?;
    if response
        .headers()
        .get(STALE_ROUTE_HEADER)
        .is_some_and(|value| value == STALE_ROUTE_VALUE)
    {
        return Err(StaleTunnelRoute.into());
    }
    anyhow::ensure!(
        response.status() == reqwest::StatusCode::SWITCHING_PROTOCOLS,
        "tunnel establishment answered {}",
        response.status()
    );
    let upgraded = response.upgrade().await?;
    let (sender, connection) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(upgraded))
        .await?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(sender)
}

fn inner_request(
    control: &TunnelControl,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: TunnelBody,
) -> anyhow::Result<Request<TunnelBody>> {
    let mut inner = Request::builder().method(method).uri(url);
    for (name, value) in headers {
        if CONTROL_HEADERS
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(name))
        {
            continue;
        }
        inner = inner.header(name.as_str(), value.as_str());
    }
    inner = inner.header(SCOPE_HEADER, control.scope.as_str());
    if let Some(name) = &control.name {
        inner = inner.header(NAME_HEADER, name);
    }
    if let Some(request_id) = control.request_id {
        inner = inner.header(REQUEST_ID_HEADER, celld::js::request_id_string(request_id));
    }
    if control.capacity_handoff {
        inner = inner.header(HANDOFF_HEADER, "1");
    }
    Ok(inner.body(body)?)
}

/// Send one inner request, preferring a pooled tunnel. A pooled connection
/// can die between checkout and use, so a replayable body retries once on a
/// fresh tunnel — the same stale keep-alive race every h1 pool has. A
/// streamed body is not replayable; its pooled failure surfaces as the
/// attempt failure the caller already handles.
async fn send_inner(
    peer: &Peer<'_>,
    kind: &'static str,
    scope: &str,
    build: impl Fn(TunnelBody) -> anyhow::Result<Request<TunnelBody>>,
    body: celld::js::RequestBody,
) -> anyhow::Result<Response<PooledResponseBody>> {
    // Fork: keyed by the dialed origin, not the lease address. Nodes that
    // are reachable only through their peer listeners can publish one and
    // the same internal address, and a tunnel must never serve two nodes.
    let key = format!("{}#{kind}", celld::mesh::origin(peer.node, peer.addr));
    let replay = match &body {
        celld::js::RequestBody::Bytes(bytes) => Some(bytes.clone()),
        celld::js::RequestBody::Stream(_) => None,
    };
    let body = match body {
        celld::js::RequestBody::Bytes(bytes) => full_body(bytes),
        celld::js::RequestBody::Stream(stream_id) => {
            let payload = celld::js::take_body_stream(stream_id)
                .map_err(|error| anyhow::anyhow!("take tunnel body: {error}"))?;
            stream_body(payload)
        }
    };
    let mut body = Some(body);
    let mut pooled_attempt_failed = false;
    let watch = AnswerWatch {
        peer: peer.node,
        kind,
        scope,
    };
    // An idle tunnel proves its path first, so a call never starts on a
    // tunnel nobody has heard from.
    let pooled = match checkout(&key) {
        Some((sender, idle)) if idle < TUNNEL_PROBE_IDLE => Some(sender),
        Some((sender, idle)) => {
            let proven = probe(sender, &watch, idle).await;
            if proven.is_none() {
                // The other idle tunnels to this peer took the same path.
                // One silent probe is the evidence for all of them: asking
                // each in turn would cost this call one probe deadline per
                // tunnel.
                discard_idle(&key);
            }
            proven
        }
        None => None,
    };
    if let Some(sender) = pooled {
        match send_on_tunnel(&key, sender, build(body.take().unwrap())?, &watch, true).await {
            Ok(response) => {
                return Ok(response);
            }
            Err(error) => {
                let Some(bytes) = replay else {
                    return Err(error);
                };
                body = Some(full_body(bytes));
                pooled_attempt_failed = true;
            }
        }
    }
    let sender = match establish_within_deadline(peer, kind, scope).await {
        Ok(sender) => sender,
        // The pooled attempt above may have written the request before it
        // failed, so only an establishment that was the first step of this
        // call proves that nothing was sent.
        Err(error) if pooled_attempt_failed => return Err(error),
        Err(error) => return Err(error.context(TunnelNotEstablished)),
    };
    send_on_tunnel(&key, sender, build(body.take().unwrap())?, &watch, false).await
}

/// Fork: the whole establishment has a deadline: the connection, the TLS
/// handshake, the upgrade answer and the inner handshake.
///
/// The client's connect timeout covers the connection and TLS only. The
/// upgrade answer had no bound: a peer that accepted the connection and did
/// not answer (a listener whose accept loop is busy, an ingress that took
/// the connection for a node that is not there yet) held the call until its
/// caller gave up. No application request has left this node at that point,
/// so the call is dispatched again, on a new connection, well inside the
/// operation deadline.
const ESTABLISH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(4);

async fn establish_within_deadline(
    peer: &Peer<'_>,
    kind: &'static str,
    scope: &str,
) -> anyhow::Result<TunnelSender> {
    let started = Instant::now();
    let established = tokio::time::timeout(ESTABLISH_DEADLINE, establish(peer, kind)).await;
    let elapsed = started.elapsed();
    let outcome = match &established {
        Ok(Ok(_)) => "established",
        Ok(Err(_)) => "failed",
        Err(_) => "timed out",
    };
    if established.is_err() {
        celld::waits::count(&celld::waits::TUNNEL_TIMED_OUT);
    }
    if elapsed >= celld::waits::SLOW {
        celld::waits::count(&celld::waits::TUNNEL_SLOW);
        tracing::warn!(
            event = "peer_tunnel_slow",
            peer = peer.node,
            origin = %celld::mesh::origin(peer.node, peer.addr),
            kind,
            scope,
            outcome,
            elapsed_ms = elapsed.as_millis() as u64,
            "the tunnel to a peer took more than a second to establish"
        );
    }
    match established {
        Ok(Ok(sender)) => {
            celld::waits::count(&celld::waits::TUNNELS_ESTABLISHED);
            Ok(sender)
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(anyhow::anyhow!(
            "tunnel establishment to {} took more than {}ms",
            peer.node,
            ESTABLISH_DEADLINE.as_millis()
        )),
    }
}

/// What the log line of a slow owner needs to say whose call it was.
struct AnswerWatch<'a> {
    peer: &'a str,
    kind: &'static str,
    scope: &'a str,
}

async fn send_on_tunnel(
    key: &str,
    mut sender: TunnelSender,
    request: Request<TunnelBody>,
    watch: &AnswerWatch<'_>,
    pooled: bool,
) -> anyhow::Result<Response<PooledResponseBody>> {
    // Fork: an owner that has not answered after a second is reported once,
    // while the call still waits. The wait itself has no bound here: the
    // request is on the wire, and the owner may be running it.
    let started = Instant::now();
    let answer = sender.send_request(request);
    tokio::pin!(answer);
    let response = match tokio::time::timeout(celld::waits::SLOW, &mut answer).await {
        Ok(response) => response,
        Err(_) => {
            celld::waits::count(&celld::waits::OWNER_SLOW);
            tracing::warn!(
                event = "peer_answer_slow",
                peer = watch.peer,
                kind = watch.kind,
                scope = watch.scope,
                pooled,
                "a forwarded call has waited more than a second for the owner's answer"
            );
            let response = answer.await;
            tracing::warn!(
                event = "peer_answer_ended",
                peer = watch.peer,
                kind = watch.kind,
                scope = watch.scope,
                pooled,
                ok = response.is_ok(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "the slow forwarded call was answered"
            );
            response
        }
    }?;
    let reusable =
        (response.status() != StatusCode::SWITCHING_PROTOCOLS).then(|| (key.to_string(), sender));
    Ok(response.map(|body| PooledResponseBody { body, reusable }))
}

/// An inner response owns its tunnel until the body finishes successfully.
/// Returning the sender at the response head makes active replies consume the
/// idle-pool bound. Sustained RPC concurrency then creates and discards one
/// upgraded TCP connection for every overflow call.
pub(crate) struct PooledResponseBody {
    body: Incoming,
    reusable: Option<(String, TunnelSender)>,
}

impl Body for PooledResponseBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        match std::pin::Pin::new(&mut self.body).poll_frame(cx) {
            std::task::Poll::Ready(None) => {
                if let Some((key, sender)) = self.reusable.take() {
                    park(&key, sender);
                }
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Ready(Some(Err(error))) => {
                // The unread or failed stream cannot carry another request.
                self.reusable.take();
                std::task::Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        // Force one final poll while the sender is still attached. A zero-byte
        // response can otherwise skip `poll_frame` and close a reusable tunnel.
        self.reusable.is_none() && self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

pub(crate) async fn fetch(
    peer: &Peer<'_>,
    control: &TunnelControl,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: celld::js::RequestBody,
) -> anyhow::Result<Response<PooledResponseBody>> {
    send_inner(
        peer,
        "do",
        &control.scope,
        |body| inner_request(control, &url, &method, &headers, body),
        body,
    )
    .await
}

pub(crate) const METHOD_HEADER: &str = "x-cells-rpc-method";

/// One inner request, one RPC: the method name rides a header, the
/// arguments ride the body, and the content type says which encoding the
/// caller used.
async fn serve_rpc(upgraded: hyper::upgrade::Upgraded, app: AppHandle) {
    let service = service_fn(move |inner: Request<Incoming>| {
        let app = app.clone();
        async move {
            let Some(scope) = inner
                .headers()
                .get(SCOPE_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .filter(|scope| celld_logic::cell::valid_cell_scope(scope))
            else {
                return Ok::<_, Infallible>(peer_response(malformed_scope()));
            };
            let name = inner
                .headers()
                .get(NAME_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let structured = inner
                .headers()
                .get(hyper::header::CONTENT_TYPE)
                .is_some_and(|value| value.as_bytes() == b"application/octet-stream");
            let Some(method) = inner
                .headers()
                .get(METHOD_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
            else {
                return Ok::<_, Infallible>(peer_response(response(
                    StatusCode::BAD_REQUEST,
                    "RPC method header is missing",
                )));
            };
            let body =
                match collect_limited_body(inner.into_body(), MAX_PEER_FORWARD_BODY_BYTES).await {
                    Ok(body) => body,
                    Err(error) => {
                        return Ok(peer_response(body_read_error("tunnel RPC", error)));
                    }
                };
            let args = if structured {
                celld::js::RpcData::V8(body)
            } else {
                match String::from_utf8(body.to_vec()) {
                    Ok(json) => celld::js::RpcData::Json(json),
                    Err(_) => {
                        return Ok(peer_response(response(
                            StatusCode::BAD_REQUEST,
                            "JSON RPC arguments are not UTF-8",
                        )));
                    }
                }
            };
            let reply = dispatch_forwarded_rpc(app, scope, name, method, args).await;
            Ok(reply)
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(upgraded, service)
        .await;
}

/// Node A: one RPC through the pooled rpc tunnel.
pub(crate) async fn rpc(
    peer: &Peer<'_>,
    scope: &str,
    name: Option<&str>,
    method: &str,
    args: &celld::js::RpcData,
) -> anyhow::Result<Response<PooledResponseBody>> {
    let (content_type, payload) = match args {
        celld::js::RpcData::Json(json) => ("application/json", Bytes::from(json.clone())),
        celld::js::RpcData::V8(bytes) => ("application/octet-stream", bytes.clone()),
    };
    send_inner(
        peer,
        "rpc",
        scope,
        |body| {
            let mut inner = Request::builder()
                .method("POST")
                .uri("/")
                .header(SCOPE_HEADER, scope)
                .header(METHOD_HEADER, method)
                .header(hyper::header::CONTENT_TYPE, content_type);
            if let Some(name) = name {
                inner = inner.header(NAME_HEADER, name);
            }
            Ok(inner.body(body)?)
        },
        celld::js::RequestBody::Bytes(payload),
    )
    .await
}

/// The owner half of a tunneled WebSocket 101, parked until the caller's own
/// client socket finishes upgrading.
static TUNNEL_UPGRADES: std::sync::OnceLock<
    std::sync::Mutex<HashMap<u64, hyper::upgrade::OnUpgrade>>,
> = std::sync::OnceLock::new();
static NEXT_TUNNEL_UPGRADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn park_upgrade(upgrade: hyper::upgrade::OnUpgrade) -> u64 {
    let id = NEXT_TUNNEL_UPGRADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TUNNEL_UPGRADES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(id, upgrade);
    id
}

fn remove_upgrade(parked: u64) -> Option<hyper::upgrade::OnUpgrade> {
    TUNNEL_UPGRADES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&parked)
}

/// Own one parked upgrade after its numeric id returns from JavaScript.
///
/// The id itself releases nothing. Binding it to this value makes every early
/// response exit and every cancelled executor task remove the stored upgrade.
/// A successful splice consumes the same value and takes the connection once.
pub(crate) struct TunnelUpgradeClaim {
    upgrade: hyper::upgrade::OnUpgrade,
}

pub(crate) fn claim_upgrade(parked: u64) -> anyhow::Result<TunnelUpgradeClaim> {
    let upgrade = remove_upgrade(parked)
        .ok_or_else(|| anyhow::anyhow!("tunneled upgrade {parked} is gone"))?;
    Ok(TunnelUpgradeClaim { upgrade })
}

impl TunnelUpgradeClaim {
    fn into_upgrade(self) -> hyper::upgrade::OnUpgrade {
        self.upgrade
    }
}

/// Set when this node starts its shutdown handoff. A spliced socket belongs
/// to a cell on another node, so no cell handoff here ever closes it.
static SPLICE_DRAIN: std::sync::OnceLock<tokio::sync::watch::Sender<bool>> =
    std::sync::OnceLock::new();

fn splice_drain() -> &'static tokio::sync::watch::Sender<bool> {
    SPLICE_DRAIN.get_or_init(|| tokio::sync::watch::channel(false).0)
}

/// Close every WebSocket this node only relays, with code 1012, at the next
/// frame boundary. The client reconnects through a node that stays. Without
/// this the relay ended when the process exited: the client saw an abnormal
/// 1006, and the exit itself waited out the connection grace for a socket
/// whose owner had no reason to close it.
pub(crate) fn close_spliced_websockets() {
    splice_drain().send_replace(true);
}

/// Splice the upgraded client socket to the tunneled owner: the hop stops
/// dispatching WebSocket frames and copies bytes until either side closes.
///
/// Fork: when this node's shutdown ends the relay, the hop sends the client
/// a Close and then keeps relaying what the client sent before it saw that
/// Close. It stops at the client's own Close, which answers the hop and is
/// not for the owner, at the end of the stream, or after the linger. Ended
/// at once, the relay dropped those frames: the client had sent them on an
/// open socket, and the owner, which stays, never saw them.
pub(crate) async fn splice<S>(client: S, parked: TunnelUpgradeClaim) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let upgrade = parked.into_upgrade();
    let inner = upgrade.await?;
    let inner = TokioIo::new(inner);
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut inner_read, mut inner_write) = tokio::io::split(inner);
    let mut drain = splice_drain().subscribe();
    let hop_closed = std::sync::atomic::AtomicBool::new(false);
    // One future owns the client's direction for the whole splice, so the
    // bytes it holds between a read and a write are never dropped while the
    // relay still runs.
    let client_to_owner = copy_client_to_owner(&mut client_read, &mut inner_write, &hop_closed);
    let mut client_to_owner = std::pin::pin!(client_to_owner);
    let linger = celld::asyncrt::select! {
        _ = &mut client_to_owner => {
            // The client went away; the owner sees EOF through the tunnel
            // and runs its own close dispatch.
            None
        }
        can_append_close = copy_owner_to_client(&mut inner_read, &mut client_write, &mut drain) => {
            // A second Close fails browser channels. An incomplete frame
            // would consume a synthetic Close as payload, so only append at
            // a frame boundary before the owner starts closing.
            if can_append_close {
                let draining = *drain.borrow();
                let reason: &[u8] = if draining {
                    b"service restart"
                } else {
                    b"owner unavailable"
                };
                // From here the client's Close answers this hop.
                hop_closed.store(true, std::sync::atomic::Ordering::Release);
                let frame = server_close_frame(1012, reason);
                let written = client_write.write_all(&frame).await.is_ok()
                    && client_write.flush().await.is_ok();
                // An owner that is gone takes no more frames, so only a
                // shutdown of this hop has anything left to relay.
                (written && draining).then(celld::env_vars::websocket_close_linger)
            } else {
                None
            }
        }
    };
    if let Some(linger) = linger.filter(|linger| !linger.is_zero()) {
        let _ = tokio::time::timeout(linger, &mut client_to_owner).await;
    }
    Ok(())
}

/// An unmasked Close frame, as a server sends it. `reason` is at most 123
/// bytes, the limit of a control frame.
fn server_close_frame(code: u16, reason: &[u8]) -> Vec<u8> {
    debug_assert!(reason.len() <= 123);
    let mut frame = Vec::with_capacity(4 + reason.len());
    frame.push(0x88);
    frame.push(2 + reason.len() as u8);
    frame.extend_from_slice(&code.to_be_bytes());
    frame.extend_from_slice(reason);
    frame
}

/// Relay the client's bytes to the owner until the client stops, the owner
/// stops taking them, or, once this hop has sent its own Close, the client
/// answers it. That answer is withheld: the owner's socket then ends as it
/// does when the hop goes away, and the frames before it have reached the
/// owner in order.
async fn copy_client_to_owner<R, W>(
    client: &mut R,
    owner: &mut W,
    hop_closed: &std::sync::atomic::AtomicBool,
) where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut scanner = celld_logic::schedule::WebSocketFrameScanner::default();
    let mut buffer = [0u8; 8192];
    loop {
        let read = match client.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        // The scan runs from the first byte, so the frame boundaries are
        // known when a shutdown starts. It decides nothing before that: a
        // Close the client sends on its own goes to the owner like any frame.
        let close_at = scanner.find_close(&buffer[..read]);
        let forward = match close_at {
            Some(at) if hop_closed.load(std::sync::atomic::Ordering::Acquire) => at,
            _ => read,
        };
        if owner.write_all(&buffer[..forward]).await.is_err() || owner.flush().await.is_err() {
            return;
        }
        if forward < read {
            return;
        }
    }
}

/// Return whether owner EOF, a read error, or this node's shutdown leaves
/// room for a Close. A client write failure ends the splice without any
/// further writes. A shutdown ends the copy at the first frame boundary; if
/// the owner already started its own Close, the copy runs to the owner's EOF
/// as before.
async fn copy_owner_to_client<R, W>(
    owner: &mut R,
    client: &mut W,
    drain: &mut tokio::sync::watch::Receiver<bool>,
) -> bool
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut scanner = celld_logic::schedule::WebSocketCloseScanner::default();
    let mut buffer = [0u8; 8192];
    let mut draining = false;
    loop {
        if draining && scanner.can_append_close() {
            return true;
        }
        let read = celld::asyncrt::select_biased! {
            "owner bytes already readable are relayed before a shutdown ends the relay";
            read = owner.read(&mut buffer) => read,
            _ = drain.wait_for(|draining| *draining), if !draining => {
                draining = true;
                continue;
            }
        };
        let read = match read {
            Ok(0) | Err(_) => return scanner.can_append_close(),
            Ok(read) => read,
        };
        if client.write_all(&buffer[..read]).await.is_err() {
            return false;
        }
        scanner.observe(&buffer[..read]);
        // Flush before waiting for more owner bytes, including a peer's
        // closing-handshake response. Buffered writers must make progress.
        if client.flush().await.is_err() {
            return false;
        }
    }
}

type TunnelBody = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

fn full_body(bytes: Bytes) -> TunnelBody {
    BodyExt::boxed_unsync(http_body_util::Full::new(bytes).map_err(|never| match never {}))
}

fn stream_body(payload: HttpChunkStream) -> TunnelBody {
    let frames = payload.map(|chunk| {
        chunk
            .map(|data| hyper::body::Frame::data(Bytes::from(data)))
            .map_err(std::io::Error::other)
    });
    BodyExt::boxed_unsync(http_body_util::StreamBody::new(frames))
}

/// The inner response body as the chunk stream the reply path already
/// speaks.
pub(crate) fn response_stream(body: PooledResponseBody) -> HttpChunkStream {
    Box::pin(
        http_body_util::BodyStream::new(body)
            .try_filter_map(|frame| async move { Ok(frame.into_data().ok()) })
            .map_ok(|data: Bytes| data.to_vec())
            .map_err(|error| error.to_string()),
    )
}

#[cfg(all(test, celld_internal_tests))]
mod private_tests {
    include!(env!("CELLD_CONFORMANCE_PEER_TUNNEL_TESTS"));
}
