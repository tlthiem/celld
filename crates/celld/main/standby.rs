// Fork addition (tlthiem/celld). Apache-2.0 license.

//! A node that waits for its first deployment answers on both listeners.
//!
//! A node can start before the first `celld deploy`: it waits for the
//! pointer and then serves it. Its listeners are bound before that wait,
//! and nothing accepted on them, so every connection sat in the kernel's
//! listen queue: a health check hung until its client gave up, the queue
//! filled, and `POST /shutdown` got no answer either.
//!
//! While the wait lasts, this serves both listeners with fixed answers. The
//! health path says that the node is not healthy and why, every other
//! public path answers 503, and the internal listener takes `/shutdown`
//! and the log levels. Each answer closes its connection, so none of these
//! connections lives into normal operation. Nothing here reads the bucket
//! or holds a lease: the node has neither a deployment nor a cell.

use std::convert::Infallible;
use std::future::Future;

use hyper::body::Incoming;
use hyper::{Method, Request, StatusCode};

use super::*;

/// The state header of every answer a waiting node gives.
const STATE_HEADER: &str = "x-celld-state";
const STATE_VALUE: &str = "no-deployment";
/// Connections served at one time. One past it is closed unanswered, as
/// the full listen queue closed it before.
const MAX_CONNECTIONS: usize = 1024;
/// How long a connection has to send its request head.
const HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// After `/shutdown`: time for its answer to reach the caller.
const SHUTDOWN_FLUSH: std::time::Duration = std::time::Duration::from_millis(200);

fn waiting(status: StatusCode, body: &'static str) -> HttpReply {
    let mut reply = response(status, body);
    let headers = reply.headers_mut();
    headers.insert(
        hyper::header::HeaderName::from_static(STATE_HEADER),
        hyper::header::HeaderValue::from_static(STATE_VALUE),
    );
    headers.insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("close"),
    );
    reply
}

fn unavailable() -> HttpReply {
    let mut reply = waiting(
        StatusCode::SERVICE_UNAVAILABLE,
        "{\"error\":\"no_deployment\",\"message\":\"this node has no deployment yet\"}",
    );
    reply.headers_mut().insert(
        hyper::header::RETRY_AFTER,
        hyper::header::HeaderValue::from_static("2"),
    );
    reply
}

fn public(request: &Request<Incoming>) -> HttpReply {
    match request.uri().path() {
        "/.well-known/celld/health" => waiting(
            StatusCode::SERVICE_UNAVAILABLE,
            "{\"ok\":false,\"reason\":\"no_deployment\"}",
        ),
        _ => unavailable(),
    }
}

async fn internal(request: Request<Incoming>, shutdown: mpsc::UnboundedSender<()>) -> HttpReply {
    let path = request.uri().path().to_string();
    let post = request.method() == Method::POST;
    // Fork: the operator token guards this listener as it guards the
    // internal one. No fleet secret is loaded yet, so only the token works.
    let path_and_query = request
        .uri()
        .path_and_query()
        .map_or_else(|| path.clone(), ToString::to_string);
    let refused =
        celld::operator_auth::refusal(None, request.method(), &path_and_query, request.headers());
    let mut reply = match path.as_str() {
        _ if refused.is_some() => {
            let (status, body) = refused.expect("checked");
            waiting(status, body)
        }
        "/shutdown" if post => {
            let _ = shutdown.send(());
            waiting(StatusCode::OK, "{\"ok\":true}")
        }
        "/shutdown" => waiting(
            StatusCode::METHOD_NOT_ALLOWED,
            "{\"error\":\"method_not_allowed\"}",
        ),
        // The levels belong to the process, not to a deployment.
        "/log-level" if request.method() == Method::GET => log_level_response(),
        "/log-level" if post => internal_log_level(request).await,
        "/state" => waiting(
            StatusCode::SERVICE_UNAVAILABLE,
            "{\"error\":\"no_deployment\",\"awaiting_deployment\":true}",
        ),
        "/reload" if post => waiting(
            StatusCode::SERVICE_UNAVAILABLE,
            "{\"ok\":false,\"outcome\":\"unavailable\",\"error\":\"no deployment yet; the node serves the first one as soon as it exists\"}",
        ),
        _ => unavailable(),
    };
    reply.headers_mut().insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("close"),
    );
    reply
}

async fn serve(
    stream: tokio::net::TcpStream,
    internal_surface: bool,
    shutdown: mpsc::UnboundedSender<()>,
) {
    let _ = stream.set_nodelay(true);
    let service = service_fn(move |request: Request<Incoming>| {
        let shutdown = shutdown.clone();
        async move {
            Ok::<_, Infallible>(if internal_surface {
                internal(request, shutdown).await
            } else {
                public(&request)
            })
        }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .keep_alive(false);
    // A broken or silent connection is the client's; nothing ran for it.
    let _ = builder
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

/// Wait for `deployment` and answer on both listeners meanwhile. Returns
/// what the wait returns. `POST /shutdown` ends the process: a node without
/// a deployment has nothing to hand off.
pub(super) async fn serve_until<T>(
    public_listener: &tokio::net::TcpListener,
    internal_listener: &tokio::net::TcpListener,
    deployment: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let (shutdown_tx, mut shutdown_rx) = mpsc::unbounded_channel();
    let mut connections = FuturesUnordered::new();
    tokio::pin!(deployment);
    loop {
        celld::asyncrt::select! {
            result = &mut deployment => {
                // Dropping the connections closes the ones still open:
                // each has had its one answer, or sent no request.
                return result;
            }
            accepted = public_listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    if connections.len() < MAX_CONNECTIONS {
                        connections.push(serve(stream, false, shutdown_tx.clone()));
                    }
                }
            }
            accepted = internal_listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    if connections.len() < MAX_CONNECTIONS {
                        connections.push(serve(stream, true, shutdown_tx.clone()));
                    }
                }
            }
            Some(()) = connections.next(), if !connections.is_empty() => {}
            Some(()) = shutdown_rx.recv() => {
                tracing::info!(
                    event = "shutdown_without_deployment",
                    "shutdown requested while the node waited for its first deployment"
                );
                // Let the answer to the caller leave, then stop.
                let _ = tokio::time::timeout(SHUTDOWN_FLUSH, async {
                    while connections.next().await.is_some() {}
                })
                .await;
                exit_flushed(0);
            }
        }
    }
}
