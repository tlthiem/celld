// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Gradual deployments on the internal listener: which version serves a
//! request, and `/deployment`, where an operator reads the split and moves
//! it.
//!
//! `GET /deployment` reads: the pointer, what this node serves, where its
//! Durable Objects run, and the request counters by version. It has no
//! request authentication, like `/state`.
//!
//! `POST /deployment/canary`, `/deployment/promote` and `/deployment/abort`
//! change what the fleet runs. They need the fleet signature that
//! `/runtime/` needs and `write=1`, like the actions under `/introspect/`.
//! Each writes the pointer with one conditional write and then makes this
//! node look at it; the other nodes follow at their next poll
//! (`CELLD_DEPLOY_POLL_S`) or at a `POST /reload`.

use std::time::Duration;

use hyper::body::Incoming;
use hyper::{HeaderMap, Method, Request, StatusCode};
use serde_json::{json, Value};

use celld::protocol::{CanaryPointer, DeployPointer};

use super::*;

/// The request header that names the version to serve: `stable`, `canary`,
/// or a version id. One the node does not serve is ignored.
const VERSION_HEADER: &str = "x-celld-version";
/// Cloudflare's header for the same: `<script>="<version id>"`.
const CLOUDFLARE_VERSION_HEADER: &str = "cloudflare-workers-version-overrides";
/// Request headers whose value keeps a client on one version.
const KEY_HEADERS: [&str; 2] = ["x-celld-version-key", "cloudflare-workers-version-key"];

/// How long an action waits for this node to follow the pointer it wrote.
const FOLLOW_TIMEOUT: Duration = Duration::from_secs(60);

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The version a request names for itself.
fn requested_version(headers: &HeaderMap, script: &str) -> Option<String> {
    if let Some(version) = header(headers, VERSION_HEADER) {
        return Some(version.to_string());
    }
    // `script="version"`, a structured-field dictionary: one member for
    // each Worker. Only this fleet's script counts.
    header(headers, CLOUDFLARE_VERSION_HEADER)?
        .split(',')
        .filter_map(|member| member.trim().split_once('='))
        .find(|(name, _)| name.trim() == script)
        .map(|(_, version)| version.trim().trim_matches('"').to_string())
}

/// The value of one cookie of the request.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(hyper::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(cookie, _)| *cookie == name)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

/// What keeps this client on one version, most explicit first: a version
/// key header, the header or the cookie the gradual deployment names, then
/// the client address.
///
/// The address is the first hop of `X-Forwarded-For` when the request has
/// one, whether or not the node trusts forwarded headers for `request.url`:
/// a client that forges it only picks its own version, which the version
/// header lets it do anyway. Without it the address of the connection
/// counts, unless that is a loopback address: a proxy on the same host
/// would put every client on one key, and the share would be all or
/// nothing. Such a request has no key and is split by a draw.
fn sticky_key(
    headers: &HeaderMap,
    canary: &CanaryPointer,
    remote: Option<std::net::IpAddr>,
) -> Option<Vec<u8>> {
    if let Some(key) = KEY_HEADERS.iter().find_map(|name| header(headers, name)) {
        return Some(key.as_bytes().to_vec());
    }
    if let Some(key) = canary
        .key_header
        .as_deref()
        .and_then(|name| header(headers, name))
    {
        return Some(key.as_bytes().to_vec());
    }
    if let Some(key) = canary
        .key_cookie
        .as_deref()
        .and_then(|name| cookie(headers, name))
    {
        return Some(key.as_bytes().to_vec());
    }
    if let Some(client) = header(headers, "x-forwarded-for")
        .and_then(|list| list.split(',').next())
        .map(str::trim)
        .filter(|client| !client.is_empty())
    {
        return Some(client.as_bytes().to_vec());
    }
    remote
        .filter(|address| !address.is_loopback())
        .map(|address| address.to_string().into_bytes())
}

/// The generation that serves a public request: the current one, or the
/// canary of a gradual deployment for its share of the requests. The flag
/// says whether two versions serve.
pub(super) fn generation_for(
    runtime: &RuntimeManager,
    headers: &HeaderMap,
    remote: Option<std::net::IpAddr>,
) -> (Arc<Generation>, bool) {
    runtime.generation_for_request(
        |script| requested_version(headers, script),
        |canary| sticky_key(headers, canary, remote),
        rand::random::<u64>,
    )
}

/// Count one answered public request for the version that served it, and
/// name that version in the answer while two versions serve.
pub(super) fn account(
    generation: &Generation,
    split: bool,
    started: Instant,
    reply: &mut HttpReply,
) {
    generation
        .stats()
        .record(reply.status().as_u16(), started.elapsed());
    if split {
        if let Ok(value) = hyper::header::HeaderValue::from_str(generation.version()) {
            reply.headers_mut().insert(
                hyper::header::HeaderName::from_static(VERSION_HEADER),
                value,
            );
        }
    }
}

// ---- /deployment ---------------------------------------------------------

fn answer(status: StatusCode, body: Value) -> HttpReply {
    let mut reply = response(status, body.to_string());
    reply.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    reply
}

fn refuse(status: StatusCode, code: &str, message: impl Into<String>) -> HttpReply {
    answer(
        status,
        json!({ "error": { "code": code, "message": message.into() } }),
    )
}

fn canary_json(canary: &CanaryPointer) -> Value {
    json!({
        "version": canary.version,
        "prefix": canary.prefix,
        "percent": canary.percent,
        "keyHeader": canary.key_header,
        "keyCookie": canary.key_cookie,
        "startedAt": canary.started_ms,
        "updatedAt": canary.updated_ms,
    })
}

fn pointer_json(pointer: &DeployPointer) -> Value {
    json!({
        "script": pointer.script_name,
        "stable": { "version": pointer.version, "prefix": pointer.prefix },
        "canary": pointer.canary.as_ref().map(canary_json),
    })
}

/// What this node serves, where its cells run, and its request counters.
/// `pointer` is the pointer as just read, when the caller has it: a canary
/// this node failed to build is reported only while the pointer still names
/// it.
async fn node_view(
    app: &AppHandle,
    runtime: &RuntimeManager,
    pointer: Option<&DeployPointer>,
) -> Value {
    let failure = celld::rollout::failure().filter(|failure| {
        pointer.is_none_or(|pointer| {
            pointer
                .canary
                .as_ref()
                .is_some_and(|canary| canary.version == failure.version)
        })
    });
    let current = runtime.generation();
    let canary = runtime.canary();
    let (by_generation, moving) = match app.introspect(IntrospectQuery::Generations).await {
        Some(IntrospectAnswer::Generations(counts, moving)) => (counts, moving),
        _ => (Default::default(), 0),
    };
    let mut cells = serde_json::Map::new();
    for (generation, count) in by_generation {
        let version = runtime
            .version_of_generation(generation)
            .unwrap_or_else(|| "unknown".to_string());
        let total = cells.get(&version).and_then(Value::as_u64).unwrap_or(0);
        cells.insert(version, json!(total + count as u64));
    }
    let role = |version: &str| {
        if version == current.version() {
            "stable"
        } else if canary
            .as_ref()
            .is_some_and(|canary| canary.generation.version() == version)
        {
            "canary"
        } else {
            "previous"
        }
    };
    let versions: Vec<Value> = celld::rollout::all_stats()
        .into_iter()
        .map(|(version, stats)| {
            json!({
                "version": version,
                "role": role(&version),
                "requests": stats.requests,
                "errors": stats.errors,
                "status": stats.status,
                "latencyMs": stats.latency_ms,
            })
        })
        .collect();
    json!({
        "stable": { "version": current.version(), "generation": current.id() },
        "canary": canary.as_ref().map(|canary| json!({
            "version": canary.generation.version(),
            "generation": canary.generation.id(),
            "percent": canary.pointer.percent,
            "keyHeader": canary.pointer.key_header,
            "keyCookie": canary.pointer.key_cookie,
        })),
        // A canary the pointer names and this node could not build: the
        // stable version serves its share here.
        "canaryError": failure,
        // Durable Objects in memory on this node, by the version they run,
        // and the ones changing version right now.
        "cells": { "byVersion": cells, "moving": moving },
        // Public requests answered on this node since it started.
        "versions": versions,
    })
}

async fn status(app: &AppHandle, runtime: &RuntimeManager) -> HttpReply {
    let pointer = match celld::introspect::bucket() {
        Some(bucket) => match celld::rollout::pointer(bucket).await {
            Ok(pointer) => Some(pointer),
            Err(error) => {
                return refuse(
                    StatusCode::BAD_GATEWAY,
                    "pointer_unreadable",
                    format!("{error:#}"),
                )
            }
        },
        None => None,
    };
    let serving = node_view(app, runtime, pointer.as_ref()).await;
    // In step: this node serves exactly the versions the pointer names, at
    // the share and with the sticky key it names.
    let serving_canary = runtime.canary();
    let in_sync = pointer.as_ref().is_some_and(|pointer| {
        runtime.generation().version() == pointer.version
            && match (&pointer.canary, &serving_canary) {
                (None, None) => true,
                (Some(named), Some(served)) => {
                    served.generation.version() == named.version
                        && served.pointer.percent == named.percent
                        && served.pointer.key_header == named.key_header
                        && served.pointer.key_cookie == named.key_cookie
                }
                _ => false,
            }
    });
    answer(
        StatusCode::OK,
        json!({
            "scope": "node",
            "node": app.peer_auth.source(),
            // The fleet's truth, read from the bucket now.
            "pointer": pointer.as_ref().map(pointer_json),
            "serving": serving,
            "inSync": in_sync,
            "pollSeconds": celld::generation::poll_interval().as_secs(),
        }),
    )
}

/// Make this node look at the pointer now, and wait until it has.
async fn follow(app: &AppHandle) -> Value {
    let (reply, receive) = oneshot::channel();
    if app
        .reload
        .send(ReloadRequest {
            force: false,
            reply: Some(reply),
        })
        .is_err()
    {
        return json!("unavailable");
    }
    match tokio::time::timeout(FOLLOW_TIMEOUT, receive).await {
        Ok(Ok(ReloadOutcome::Failed { error, .. })) => json!({ "failed": error }),
        Ok(Ok(_)) => json!("followed"),
        _ => json!("pending"),
    }
}

async fn action(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    step: &str,
) -> HttpReply {
    let body = match introspect::action_body(request, app).await {
        Ok(body) => body,
        Err(reply) => return *reply,
    };
    let Some(bucket) = celld::introspect::bucket() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_bucket",
            "this node has no fleet bucket",
        );
    };
    // `None`: the member is absent. `Some(None)`: it clears the name.
    let text = |name: &str| -> Result<Option<Option<String>>, introspect::Refusal> {
        match body.get(name) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(Value::String(value)) if value.is_empty() => Ok(Some(None)),
            Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
            Some(_) => Err(Box::new(refuse(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                format!("{name} is a string or null"),
            ))),
        }
    };
    let moved = match step {
        "canary" => {
            let Some(percent) = body.get("percent").and_then(Value::as_f64) else {
                return refuse(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    "send {\"percent\": <0 to 100>} and, to start, \"version\"",
                );
            };
            let (key_header, key_cookie) = match (text("keyHeader"), text("keyCookie")) {
                (Ok(header), Ok(cookie)) => (header, cookie),
                (Err(reply), _) | (_, Err(reply)) => return *reply,
            };
            celld::rollout::set_canary(
                bucket,
                celld::rollout::CanaryRequest {
                    version: body
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    percent,
                    key_header,
                    key_cookie,
                },
                now_ms(),
            )
            .await
        }
        "promote" => celld::rollout::promote(bucket).await,
        "abort" => celld::rollout::abort(bucket).await,
        _ => unreachable!("the router names the steps"),
    };
    let pointer = match moved {
        Ok(pointer) => pointer,
        Err(error) => {
            return refuse(StatusCode::CONFLICT, "refused", format!("{error:#}"));
        }
    };
    tracing::info!(
        event = "deployment_step",
        step,
        stable = %pointer.version,
        canary = pointer.canary.as_ref().map_or("", |canary| canary.version.as_str()),
        percent = pointer.canary.as_ref().map_or(100.0, |canary| canary.percent),
        "gradual deployment step written to the pointer"
    );
    let followed = follow(app).await;
    answer(
        StatusCode::OK,
        json!({
            "ok": true,
            "step": step,
            "pointer": pointer_json(&pointer),
            // Whether this node already serves it. The others follow at
            // their next poll or at a POST /reload.
            "node": followed,
            "serving": node_view(app, runtime, Some(&pointer)).await,
        }),
    )
}

pub(super) async fn handle(request: Request<Incoming>, app: AppHandle, path: &str) -> HttpReply {
    let Some(runtime) = app.runtime.clone() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_runtime",
            "this node runs no Worker",
        );
    };
    match (request.method(), path) {
        (&Method::GET, "/deployment") => status(&app, &runtime).await,
        (_, "/deployment/canary") => action(request, &app, &runtime, "canary").await,
        (_, "/deployment/promote") => action(request, &app, &runtime, "promote").await,
        (_, "/deployment/abort") => action(request, &app, &runtime, "abort").await,
        _ => refuse(
            StatusCode::NOT_FOUND,
            "not_found",
            "no such deployment route",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                hyper::header::HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn canary(key_header: Option<&str>, key_cookie: Option<&str>) -> CanaryPointer {
        CanaryPointer {
            version: "bbbb".into(),
            prefix: "deploy/app/bbbb".into(),
            percent: 10.0,
            key_header: key_header.map(str::to_string),
            key_cookie: key_cookie.map(str::to_string),
            started_ms: 0,
            updated_ms: 0,
        }
    }

    fn key(pairs: &[(&str, &str)], canary: &CanaryPointer, remote: Option<&str>) -> Option<String> {
        sticky_key(
            &headers(pairs),
            canary,
            remote.map(|address| address.parse().unwrap()),
        )
        .map(|key| String::from_utf8(key).unwrap())
    }

    #[test]
    fn a_request_names_its_version_in_either_header() {
        let named = |pairs: &[(&str, &str)]| requested_version(&headers(pairs), "app");
        assert_eq!(named(&[]), None);
        assert_eq!(
            named(&[("x-celld-version", "canary")]).as_deref(),
            Some("canary")
        );
        assert_eq!(
            named(&[(
                "cloudflare-workers-version-overrides",
                r#"other="1111", app="bbbb""#
            )])
            .as_deref(),
            Some("bbbb")
        );
        // Another Worker's version says nothing about this one.
        assert_eq!(
            named(&[("cloudflare-workers-version-overrides", r#"other="1111""#)]),
            None
        );
        // celld's own header wins.
        assert_eq!(
            named(&[
                ("cloudflare-workers-version-overrides", r#"app="bbbb""#),
                ("x-celld-version", "stable"),
            ])
            .as_deref(),
            Some("stable")
        );
    }

    #[test]
    fn the_sticky_key_is_the_most_explicit_one_the_request_has() {
        let plain = canary(None, None);
        let named = canary(Some("x-user"), Some("session"));
        let all = [
            ("x-celld-version-key", "explicit"),
            ("x-user", "user-7"),
            ("cookie", "theme=dark; session=abc"),
            ("x-forwarded-for", "203.0.113.9, 10.0.0.1"),
        ];
        assert_eq!(
            key(&all, &named, Some("198.51.100.4")).as_deref(),
            Some("explicit")
        );
        assert_eq!(
            key(&all[1..], &named, Some("198.51.100.4")).as_deref(),
            Some("user-7")
        );
        assert_eq!(
            key(&all[2..], &named, Some("198.51.100.4")).as_deref(),
            Some("abc")
        );
        assert_eq!(
            key(&all[3..], &named, Some("198.51.100.4")).as_deref(),
            Some("203.0.113.9")
        );
        assert_eq!(
            key(&[], &named, Some("198.51.100.4")).as_deref(),
            Some("198.51.100.4")
        );
        // A header or a cookie counts only when the deployment names it.
        assert_eq!(key(&all[1..], &plain, None).as_deref(), Some("203.0.113.9"));
        assert_eq!(
            key(&[("cloudflare-workers-version-key", "cf")], &plain, None).as_deref(),
            Some("cf")
        );
    }

    #[test]
    fn a_proxy_on_the_same_host_is_no_key() {
        let plain = canary(None, None);
        assert_eq!(key(&[], &plain, Some("127.0.0.1")), None);
        assert_eq!(key(&[], &plain, Some("::1")), None);
        assert_eq!(key(&[], &plain, None), None);
        assert_eq!(
            key(&[("x-forwarded-for", " ")], &plain, Some("127.0.0.1")),
            None
        );
    }

    #[test]
    fn a_cookie_is_found_among_the_others() {
        let found = |value: &str, name: &str| {
            cookie(&headers(&[("cookie", value)]), name).map(str::to_string)
        };
        assert_eq!(
            found("a=1; session=xyz; b=2", "session").as_deref(),
            Some("xyz")
        );
        assert_eq!(found("session=", "session"), None);
        assert_eq!(found("mysession=1", "session"), None);
    }
}
