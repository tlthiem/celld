// Fork addition (tlthiem/celld). Apache-2.0 license.

//! `/introspect/`: what the fleet runs besides HTTP, as JSON, on the
//! internal listener.
//!
//! - cron triggers: schedule, last and next run, the node that ran it
//! - queues: backlog, oldest message, in-flight, counters, dead letters
//! - workflows: instances by status, one instance with its steps
//! - Durable Objects: classes, instance counts, instances with their owner
//!
//! A `GET` reads and changes nothing. Like `/state` it has no request
//! authentication, so it returns names, counts, times and error messages
//! and never a message body, a workflow parameter or a step result (those
//! are behind the signed `/runtime/` route).
//!
//! A `POST` is an operator action: trigger a cron now, pause, resume,
//! purge or redrive a queue, pause, resume, restart or terminate a workflow
//! instance. It changes application data, so it needs the fleet signature
//! `/runtime/` needs, and `write=1` in the query.
//!
//! Each answer says whether it holds for the fleet or for this node
//! (`"scope"`). The fleet answers come from the one cell that owns the
//! state (a queue, a cron schedule, a workflow index) or from the bucket.
//! Every listing is paged, and every page costs a bounded number of cell
//! calls and bucket requests.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::{Method, Request, StatusCode};
use serde_json::{json, Value};

use celld::introspect as inventory;

use super::*;

/// A page of a listing: the default and the largest.
const DEFAULT_PAGE: usize = 50;
const MAX_PAGE: usize = 200;
/// One cell call of a read. A cell that is in a transition answers within
/// the operation deadline; a page must not wait that long for each one.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// One cell call of an action. A cron handler or a purge can take a while.
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
/// The largest answer of a cell the routes read into memory.
const MAX_CELL_ANSWER: usize = 4 << 20;
/// Cell calls and bucket requests one page makes at a time.
const FAN_OUT: usize = 16;
/// How many instances of one class a count reads from the bucket, and how
/// long the count is kept.
const COUNT_CAP: usize = 10_000;
const COUNT_TTL: Duration = Duration::from_secs(30);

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

/// A refusal on the error side of a `Result`: boxed, because a reply is
/// large and the success side is small.
pub(super) type Refusal = Box<HttpReply>;

fn not_found(what: &str) -> HttpReply {
    refuse(StatusCode::NOT_FOUND, "not_found", what)
}

fn node_of(app: &AppHandle) -> String {
    app.peer_auth.source().to_string()
}

fn query_of(request: &Request<Incoming>) -> HashMap<String, String> {
    url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn page_limit(query: &HashMap<String, String>) -> Result<usize, Refusal> {
    match query.get("limit") {
        None => Ok(DEFAULT_PAGE),
        Some(raw) => match raw.parse::<usize>() {
            Ok(limit) if (1..=MAX_PAGE).contains(&limit) => Ok(limit),
            _ => Err(Box::new(refuse(
                StatusCode::BAD_REQUEST,
                "invalid_limit",
                format!("limit is an integer from 1 through {MAX_PAGE}"),
            ))),
        },
    }
}

fn now_wall_ms() -> i64 {
    now_ms().min(i64::MAX as u64) as i64
}

// ---- calls to cells ------------------------------------------------------

enum CellCallError {
    /// The node could not dispatch or the cell did not answer in time.
    Unavailable(String),
    /// The cell answered with an error of its own.
    Refused { status: u16, message: String },
}

impl CellCallError {
    fn message(&self) -> &str {
        match self {
            Self::Unavailable(message) | Self::Refused { message, .. } => message,
        }
    }

    fn reply(&self) -> HttpReply {
        match self {
            Self::Unavailable(message) => {
                refuse(StatusCode::SERVICE_UNAVAILABLE, "cell_unavailable", message)
            }
            Self::Refused { status, message } => refuse(
                StatusCode::from_u16(*status)
                    .ok()
                    .filter(|status| status.is_client_error())
                    .unwrap_or(StatusCode::BAD_GATEWAY),
                if *status == 404 {
                    "not_found"
                } else {
                    "refused"
                },
                message,
            ),
        }
    }
}

/// POST `body` to a cell through the ordinary Durable Object routing, so
/// the node that owns the cell answers, and return the `result` member of
/// its answer.
async fn cell_call(
    app: &AppHandle,
    scope: String,
    name: Option<String>,
    url: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, CellCallError> {
    let (reply, receive) = oneshot::channel();
    let (cancel_tx, cancel) = oneshot::channel();
    let payload = celld::js::RequestBody::Bytes(Bytes::from(body.to_string()));
    // Submitted, not awaited: the dispatcher routes the call like a
    // binding's, and this side keeps its own deadline.
    let _ = app;
    let accepted = celld::js::submit_do_call(DoCallReq {
        request_id: Some(celld::js::next_request_id()),
        cancel: Some(cancel),
        deliver_abort_to_handler: false,
        scope,
        name,
        url: url.to_string(),
        method: "POST".to_string(),
        body_guard: celld::js::RequestBodyGuard::of(&payload),
        body: payload,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        reply,
        order: None,
        parent: None,
    });
    if !accepted {
        return Err(CellCallError::Unavailable(
            "the node's dispatcher is unavailable".to_string(),
        ));
    }
    // Dropped at the end of this call, also when the timeout wins: the
    // dispatch then stops waiting for a route.
    let _hangup = HangUp(Some(cancel_tx));
    let received = match tokio::time::timeout(timeout, receive).await {
        Err(_) => {
            return Err(CellCallError::Unavailable(format!(
                "no answer in {} s",
                timeout.as_secs()
            )))
        }
        Ok(Err(_)) => {
            return Err(CellCallError::Unavailable(
                "the call was dropped".to_string(),
            ))
        }
        Ok(Ok(Err(error))) => return Err(CellCallError::Unavailable(format!("{error:#}"))),
        Ok(Ok(Ok(received))) => received,
    };
    let status = received.status;
    let mut bytes = received.body;
    if let Some(mut stream) = received.stream {
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) if bytes.len() + chunk.len() <= MAX_CELL_ANSWER => {
                    bytes.extend_from_slice(&chunk);
                }
                Ok(_) => {
                    return Err(CellCallError::Unavailable(
                        "the answer is too large".to_string(),
                    ))
                }
                Err(error) => return Err(CellCallError::Unavailable(format!("{error:#}"))),
            }
        }
    }
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    if !(200..300).contains(&status) {
        let message = parsed
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).chars().take(300).collect());
        return Err(CellCallError::Refused { status, message });
    }
    parsed
        .and_then(|mut value| value.get_mut("result").map(Value::take))
        .ok_or_else(|| CellCallError::Unavailable("the cell sent no result".to_string()))
}

// ---- actions -------------------------------------------------------------

/// Read an action request: `POST`, signed with the fleet secret as
/// `/runtime/` is, with `write=1`. Returns the JSON body (`null` when
/// empty).
pub(super) async fn action_body(
    request: Request<Incoming>,
    app: &AppHandle,
) -> Result<Value, Refusal> {
    if request.method() != Method::POST {
        return Err(Box::new(refuse(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "an action is a POST",
        )));
    }
    let write = query_of(&request)
        .get("write")
        .is_some_and(|flag| flag == "1");
    let method = request.method().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map_or_else(|| request.uri().path().to_string(), ToString::to_string);
    let headers = request.headers().clone();
    let body = match collect_limited_body(request.into_body(), MAX_PEER_CONTROL_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return Err(Box::new(body_read_error("introspection action", error))),
    };
    if let Err(error) = app.peer_auth.verify(
        &method,
        &path_and_query,
        &headers,
        &body,
        app.peer_auth.source(),
    ) {
        return Err(Box::new(peer_response(refuse(
            error.status(),
            "signature_required",
            format!(
                "{}; an action is signed with the fleet secret, as /runtime/ is",
                error.message()
            ),
        ))));
    }
    if !write {
        return Err(Box::new(refuse(
            StatusCode::FORBIDDEN,
            "write_flag_required",
            "this action changes application data; repeat it with write=1",
        )));
    }
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&body).map_err(|_| {
        Box::new(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "the body is not JSON",
        ))
    })
}

// ---- the router ----------------------------------------------------------

pub(super) async fn handle(request: Request<Incoming>, app: AppHandle, path: &str) -> HttpReply {
    let Some(runtime) = app.runtime.clone() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_runtime",
            "this node runs no Worker",
        );
    };
    let segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .skip(1)
        .filter(|segment| !segment.is_empty())
        .collect();
    let get = request.method() == Method::GET;
    match segments.as_slice() {
        [] if get => index(&app, &runtime),
        ["cron"] if get => cron_list(&app, &runtime).await,
        ["cron", "trigger"] => cron_trigger(request, &app, &runtime).await,
        ["queues"] if get => queue_list(request, &app, &runtime).await,
        ["queues", queue] if get => queue_one(&app, &runtime, queue).await,
        ["queues", queue, action @ ("pause" | "resume" | "purge" | "redrive")] => {
            queue_action(request, &app, &runtime, queue, action).await
        }
        ["workflows"] if get => workflow_list(&app, &runtime).await,
        ["workflows", workflow, "instances"] if get => {
            workflow_instances(request, &app, &runtime, workflow).await
        }
        ["workflows", workflow, "instances", instance] if get => {
            workflow_instance(request, &app, &runtime, workflow, instance).await
        }
        ["workflows", workflow, "instances", instance, action @ ("pause" | "resume" | "restart" | "terminate")] => {
            workflow_action(request, &app, &runtime, workflow, instance, action).await
        }
        ["durable-objects"] if get => object_classes(request, &app, &runtime).await,
        ["durable-objects", class, "instances"] if get => {
            object_instances(request, &app, &runtime, class).await
        }
        ["durable-objects", class, "instances", id] if get => {
            object_instance(&app, &runtime, class, id).await
        }
        ["durable-objects", class, "held"] if get => {
            object_held(request, &app, &runtime, class).await
        }
        _ if !get && request.method() != Method::POST => refuse(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "use GET to read and POST for an action",
        ),
        _ => not_found("no such introspection route"),
    }
}

fn index(app: &AppHandle, runtime: &RuntimeManager) -> HttpReply {
    let generation = runtime.generation();
    answer(
        StatusCode::OK,
        json!({
            "node": node_of(app),
            "celld": env!("CARGO_PKG_VERSION"),
            "deployment": {
                "script": generation.script_name(),
                "version": generation.version(),
            },
            "routes": [
                "GET /introspect/cron",
                "POST /introspect/cron/trigger",
                "GET /introspect/queues",
                "GET /introspect/queues/<queue>",
                "POST /introspect/queues/<queue>/<pause|resume|purge|redrive>",
                "GET /introspect/workflows",
                "GET /introspect/workflows/<workflow>/instances",
                "GET /introspect/workflows/<workflow>/instances/<id>",
                "POST /introspect/workflows/<workflow>/instances/<id>/<pause|resume|restart|terminate>",
                "GET /introspect/durable-objects",
                "GET /introspect/durable-objects/<class>/instances",
                "GET /introspect/durable-objects/<class>/instances/<id>",
                "GET /introspect/durable-objects/<class>/held",
            ],
        }),
    )
}

// ---- cron ----------------------------------------------------------------

async fn cron_list(app: &AppHandle, runtime: &RuntimeManager) -> HttpReply {
    let generation = runtime.generation();
    let mut scripts = Vec::new();
    for script in &generation.inventory().scripts {
        if script.crons.is_empty() {
            continue;
        }
        let cell = celld_logic::cron::reserved_cell(&script.script);
        let mut entry = json!({
            "script": script.script,
            "version": script.version,
            "cell": cell,
        });
        match cell_call(
            app,
            cell,
            None,
            "https://cron.celld.internal/info",
            &Value::Null,
            READ_TIMEOUT,
        )
        .await
        {
            Ok(info) => {
                // The node that owns the schedule answered: it runs the
                // handlers.
                entry["node"] = info["node"].clone();
                entry["now"] = info["now"].clone();
                entry["armedAt"] = info["armedAt"].clone();
                entry["pendingRetry"] = info["pendingRetry"].clone();
                entry["crons"] = info["crons"].clone();
                entry["history"] = info["history"].clone();
            }
            Err(error) => {
                // The schedule itself is known without the cell.
                entry["crons"] = script
                    .crons
                    .iter()
                    .map(|cron| json!({ "cron": cron, "nextRun": null, "lastRun": null }))
                    .collect();
                entry["history"] = json!([]);
                entry["error"] = json!(error.message());
            }
        }
        scripts.push(entry);
    }
    answer(
        StatusCode::OK,
        json!({ "scope": "fleet", "node": node_of(app), "scripts": scripts }),
    )
}

async fn cron_trigger(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
) -> HttpReply {
    let body = match action_body(request, app).await {
        Ok(body) => body,
        Err(reply) => return *reply,
    };
    let Some(cron) = body.get("cron").and_then(Value::as_str) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "send {\"cron\": \"<expression>\"}",
        );
    };
    let generation = runtime.generation();
    let Some(script) = generation
        .inventory()
        .scripts
        .iter()
        .find(|script| script.crons.iter().any(|known| known == cron))
    else {
        return not_found("no such cron trigger in the deployment");
    };
    let cell = celld_logic::cron::reserved_cell(&script.script);
    tracing::info!(
        event = "introspect_action",
        action = "cron.trigger",
        script = %script.script,
        cron,
        "operator action"
    );
    match cell_call(
        app,
        cell,
        None,
        "https://cron.celld.internal/trigger",
        &json!({ "cron": cron }),
        ACTION_TIMEOUT,
    )
    .await
    {
        Ok(result) => answer(
            StatusCode::OK,
            json!({ "ok": true, "script": script.script, "run": result["run"] }),
        ),
        Err(error) => error.reply(),
    }
}

// ---- queues --------------------------------------------------------------

async fn queue_info(app: AppHandle, roles: inventory::QueueRoles) -> Value {
    let app = &app;
    let mut entry = json!({
        "queue": roles.queue,
        "producers": roles.producers,
        "consumerScript": roles.consumer_script,
        "deadLetterQueue": roles.dead_letter_queue,
        "deadLetterFor": roles.dead_letter_for,
    });
    match cell_call(
        app,
        celld::js::queue_cell_scope(&roles.queue),
        Some(roles.queue.clone()),
        "http://cell/",
        &json!({ "op": "info", "detail": true }),
        READ_TIMEOUT,
    )
    .await
    {
        Ok(info) => {
            let now = info["now"].as_i64().unwrap_or_else(now_wall_ms);
            let oldest = info["oldestMessageTimestamp"].as_i64();
            entry["node"] = info["node"].clone();
            entry["paused"] = info["paused"].clone();
            // Every message the queue holds for delivery: waiting, delayed
            // and in flight.
            entry["backlogCount"] = info["backlogCount"].clone();
            entry["backlogBytes"] = info["backlogBytes"].clone();
            entry["oldestMessageTimestamp"] = info["oldestMessageTimestamp"].clone();
            entry["oldestMessageAgeMs"] = json!(oldest.map(|at| (now - at).max(0)));
            entry["waitingCount"] = info["waiting"]["backlogCount"].clone();
            entry["delayedCount"] = info["delayedCount"].clone();
            entry["inFlightMessages"] = info["inFlightMessages"].clone();
            entry["inFlightBatches"] = info["inFlightBatches"].clone();
            entry["movingCount"] = info["movingCount"].clone();
            entry["deadLetterCount"] = info["deadLetterCount"].clone();
            entry["counters"] = info["counters"].clone();
            entry["consumer"] = info["consumer"].clone();
        }
        Err(error) => entry["error"] = json!(error.message()),
    }
    entry
}

async fn queue_list(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
) -> HttpReply {
    let query = query_of(&request);
    let limit = match page_limit(&query) {
        Ok(limit) => limit,
        Err(reply) => return *reply,
    };
    let generation = runtime.generation();
    let all = generation.inventory().queues();
    let cursor = query.get("cursor");
    let mut page: Vec<inventory::QueueRoles> = all
        .iter()
        .filter(|roles| cursor.is_none_or(|cursor| roles.queue.as_str() > cursor.as_str()))
        .take(limit + 1)
        .cloned()
        .collect();
    let more = page.len() > limit;
    page.truncate(limit);
    let last = page.last().map(|roles| roles.queue.clone());
    let calls: Vec<_> = page
        .into_iter()
        .map(|roles| queue_info(app.clone(), roles))
        .collect();
    let queues: Vec<Value> = futures_util::stream::iter(calls)
        .buffered(FAN_OUT)
        .collect()
        .await;
    // A queue's dead letters are the backlog of its dead-letter queue. One
    // that is not on this page is asked too: at most one more call a row.
    let mut backlog: BTreeMap<String, Value> = queues
        .iter()
        .filter_map(|queue| {
            Some((
                queue["queue"].as_str()?.to_string(),
                queue.get("backlogCount")?.clone(),
            ))
        })
        .collect();
    let missing: Vec<inventory::QueueRoles> = queues
        .iter()
        .filter_map(|queue| queue["deadLetterQueue"].as_str())
        .filter(|dead| !backlog.contains_key(*dead))
        .filter_map(|dead| all.iter().find(|roles| roles.queue == dead).cloned())
        .collect();
    let calls: Vec<_> = missing
        .into_iter()
        .map(|roles| queue_info(app.clone(), roles))
        .collect();
    let dead_letters: Vec<Value> = futures_util::stream::iter(calls)
        .buffered(FAN_OUT)
        .collect()
        .await;
    for dead in dead_letters {
        if let (Some(name), Some(count)) = (dead["queue"].as_str(), dead.get("backlogCount")) {
            backlog.insert(name.to_string(), count.clone());
        }
    }
    let queues: Vec<Value> = queues
        .into_iter()
        .map(|mut queue| {
            if let Some(dead) = queue["deadLetterQueue"].as_str() {
                queue["deadLetterBacklogCount"] = backlog.get(dead).cloned().unwrap_or(Value::Null);
            }
            queue
        })
        .collect();
    answer(
        StatusCode::OK,
        json!({
            "scope": "fleet",
            "node": node_of(app),
            "total": all.len(),
            "queues": queues,
            "nextCursor": if more { last } else { None },
        }),
    )
}

fn queue_roles(runtime: &RuntimeManager, queue: &str) -> Option<inventory::QueueRoles> {
    runtime
        .generation()
        .inventory()
        .queues()
        .into_iter()
        .find(|roles| roles.queue == queue)
}

async fn queue_one(app: &AppHandle, runtime: &RuntimeManager, queue: &str) -> HttpReply {
    let Some(roles) = queue_roles(runtime, queue) else {
        return not_found("no such queue in the deployment");
    };
    let dead_letter = roles
        .dead_letter_queue
        .as_deref()
        .and_then(|dead| queue_roles(runtime, dead));
    let mut entry = queue_info(app.clone(), roles).await;
    if let Some(dead) = dead_letter {
        let dead = queue_info(app.clone(), dead).await;
        entry["deadLetterBacklogCount"] = dead.get("backlogCount").cloned().unwrap_or(Value::Null);
    }
    entry["scope"] = json!("fleet");
    answer(StatusCode::OK, entry)
}

async fn queue_action(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    queue: &str,
    action: &str,
) -> HttpReply {
    let body = match action_body(request, app).await {
        Ok(body) => body,
        Err(reply) => return *reply,
    };
    let Some(roles) = queue_roles(runtime, queue) else {
        return not_found("no such queue in the deployment");
    };
    let mut call = json!({ "op": action });
    if action == "redrive" {
        if let Some(limit) = body.get("limit") {
            call["limit"] = limit.clone();
        }
    }
    tracing::info!(
        event = "introspect_action",
        action = %format!("queue.{action}"),
        queue,
        "operator action"
    );
    match cell_call(
        app,
        celld::js::queue_cell_scope(&roles.queue),
        Some(roles.queue.clone()),
        "http://cell/",
        &call,
        ACTION_TIMEOUT,
    )
    .await
    {
        Ok(result) => answer(
            StatusCode::OK,
            json!({ "ok": true, "queue": queue, "action": action, "result": result }),
        ),
        Err(error) => error.reply(),
    }
}

// ---- workflows -----------------------------------------------------------

async fn workflow_list(app: &AppHandle, runtime: &RuntimeManager) -> HttpReply {
    let generation = runtime.generation();
    let declared: Vec<(String, inventory::Workflow)> = generation
        .inventory()
        .scripts
        .iter()
        .flat_map(|script| {
            script
                .workflows
                .iter()
                .map(|workflow| (script.script.clone(), workflow.clone()))
        })
        .collect();
    let calls: Vec<_> = declared
        .into_iter()
        .map(|(script, workflow)| {
            let app = app.clone();
            async move {
                let app = &app;
                let mut entry = json!({
                    "name": workflow.name,
                    "script": script,
                    "binding": workflow.binding,
                    "class": workflow.class,
                });
                match cell_call(
                    app,
                    inventory::workflow_index_scope(&script, &workflow.name),
                    None,
                    "http://cell/",
                    &json!({ "op": "index.counts" }),
                    READ_TIMEOUT,
                )
                .await
                {
                    Ok(counts) => entry["instances"] = counts,
                    Err(error) => entry["error"] = json!(error.message()),
                }
                entry
            }
        })
        .collect();
    let workflows: Vec<Value> = futures_util::stream::iter(calls)
        .buffered(FAN_OUT)
        .collect()
        .await;
    answer(
        StatusCode::OK,
        json!({ "scope": "fleet", "node": node_of(app), "workflows": workflows }),
    )
}

async fn workflow_instances(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    workflow: &str,
) -> HttpReply {
    let query = query_of(&request);
    let limit = match page_limit(&query) {
        Ok(limit) => limit,
        Err(reply) => return *reply,
    };
    let generation = runtime.generation();
    let Some((script, _)) = generation.inventory().workflow(workflow) else {
        return not_found("no such workflow in the deployment");
    };
    match cell_call(
        app,
        inventory::workflow_index_scope(&script.script, workflow),
        None,
        "http://cell/",
        &json!({
            "op": "index.list",
            "status": query.get("status"),
            "cursor": query.get("cursor"),
            "limit": limit,
        }),
        READ_TIMEOUT,
    )
    .await
    {
        Ok(page) => answer(
            StatusCode::OK,
            json!({
                "scope": "fleet",
                "node": node_of(app),
                "workflow": workflow,
                "instances": page["instances"],
                "nextCursor": page["nextCursor"],
            }),
        ),
        Err(error) => error.reply(),
    }
}

/// The cell of an instance, when the workflow is declared and the id is
/// one a binding could have made.
fn workflow_instance_cell(
    runtime: &RuntimeManager,
    workflow: &str,
    instance: &str,
) -> Result<String, Refusal> {
    let generation = runtime.generation();
    let Some((script, _)) = generation.inventory().workflow(workflow) else {
        return Err(Box::new(not_found("no such workflow in the deployment")));
    };
    let valid = !instance.is_empty()
        && instance.len() <= 100
        && !instance.starts_with('-')
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !valid {
        return Err(Box::new(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_instance",
            "an instance id is at most 100 letters, digits, - and _",
        )));
    }
    Ok(inventory::workflow_instance_scope(
        &script.script,
        workflow,
        instance,
    ))
}

async fn workflow_instance(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    workflow: &str,
    instance: &str,
) -> HttpReply {
    let query = query_of(&request);
    let limit = match page_limit(&query) {
        Ok(limit) => limit,
        Err(reply) => return *reply,
    };
    let after = match query.get("after").map(|raw| raw.parse::<u64>()) {
        None => 0,
        Some(Ok(after)) => after,
        Some(Err(_)) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "invalid_after",
                "after is a step ordinal",
            )
        }
    };
    let cell = match workflow_instance_cell(runtime, workflow, instance) {
        Ok(cell) => cell,
        Err(reply) => return *reply,
    };
    // No payloads here: this route is not authenticated. Parameters and
    // step results are read through the signed `/runtime/` route.
    match cell_call(
        app,
        cell.clone(),
        None,
        "http://cell/",
        &json!({ "op": "describe", "after": after, "limit": limit }),
        READ_TIMEOUT,
    )
    .await
    {
        Ok(mut described) => {
            if described["exists"] != json!(true) {
                return not_found("no such workflow instance");
            }
            described["scope"] = json!("fleet");
            described["cell"] = json!(cell);
            answer(StatusCode::OK, described)
        }
        Err(error) => error.reply(),
    }
}

async fn workflow_action(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    workflow: &str,
    instance: &str,
    action: &str,
) -> HttpReply {
    if let Err(reply) = action_body(request, app).await {
        return *reply;
    }
    let cell = match workflow_instance_cell(runtime, workflow, instance) {
        Ok(cell) => cell,
        Err(reply) => return *reply,
    };
    tracing::info!(
        event = "introspect_action",
        action = %format!("workflow.{action}"),
        workflow,
        instance,
        "operator action"
    );
    match cell_call(
        app,
        cell,
        None,
        "http://cell/",
        &json!({ "op": action }),
        ACTION_TIMEOUT,
    )
    .await
    {
        Ok(result) => answer(
            StatusCode::OK,
            json!({
                "ok": true,
                "workflow": workflow,
                "id": instance,
                "action": action,
                "status": result["status"],
            }),
        ),
        Err(error) => error.reply(),
    }
}

// ---- Durable Objects -----------------------------------------------------

/// The user classes of the deployment, with the script that exports each.
fn object_class_list(runtime: &RuntimeManager) -> Vec<(String, String)> {
    let generation = runtime.generation();
    generation
        .inventory()
        .scripts
        .iter()
        .flat_map(|script| {
            script
                .durable_objects
                .iter()
                .filter(|class| !class.reserved)
                .map(|class| (class.class.clone(), script.script.clone()))
        })
        .collect()
}

/// Per class: when it was counted, the count, and whether it is exact.
type Counts = HashMap<String, (Instant, usize, bool)>;
static COUNTS: Mutex<Option<Counts>> = Mutex::new(None);

/// The number of instances of a class in the bucket, counted at most once
/// in [`COUNT_TTL`] and up to [`COUNT_CAP`].
async fn fleet_count(class: &str) -> Option<Value> {
    let bucket = inventory::bucket()?;
    let cached = COUNTS
        .lock()
        .expect("count cache poisoned")
        .as_ref()
        .and_then(|counts| counts.get(class).copied())
        .filter(|(at, _, _)| at.elapsed() < COUNT_TTL);
    let (count, exact) = match cached {
        Some((_, count, exact)) => (count, exact),
        None => {
            let (count, exact) = inventory::count_cells(bucket, class, COUNT_CAP)
                .await
                .inspect_err(|error| {
                    tracing::warn!(event = "introspect_count_failed", class, %error);
                })
                .ok()?;
            COUNTS
                .lock()
                .expect("count cache poisoned")
                .get_or_insert_with(HashMap::new)
                .insert(class.to_string(), (Instant::now(), count, exact));
            (count, exact)
        }
    };
    Some(json!({ "count": count, "exact": exact }))
}

async fn object_classes(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
) -> HttpReply {
    let count = query_of(&request)
        .get("count")
        .is_none_or(|flag| flag != "0");
    let census = match app.introspect(IntrospectQuery::Classes).await {
        Some(IntrospectAnswer::Classes(census)) => census,
        _ => BTreeMap::new(),
    };
    let mut namespaces = Vec::new();
    for (class, script) in object_class_list(runtime) {
        let held = census.get(&class).copied().unwrap_or_default();
        namespaces.push(json!({
            "class": class,
            "script": script,
            // The fleet: every instance that ever wrote, from the bucket.
            // `exact` is false when the class has more than the count read.
            "instances": if count { fleet_count(&class).await } else { None },
            // This node: the instances it owns, and the ones in memory.
            "node": { "owned": held.owned, "resident": held.resident },
        }));
    }
    answer(
        StatusCode::OK,
        json!({
            "scope": "fleet",
            "node": node_of(app),
            "namespaces": namespaces,
        }),
    )
}

fn cell_view_json(view: &celld_logic::CellView, runtime: &RuntimeManager) -> Value {
    let now = now_wall_ms();
    json!({
        "state": view.phase,
        "epoch": view.epoch,
        "version": runtime.version_of_generation(view.generation),
        "alarmAt": view.alarm_at_ms,
        "lastActiveAt": now - view.idle_ms.min(i64::MAX as u64) as i64,
        "websockets": view.websockets,
        "activeRequests": view.active_requests,
        // The SQLite files on this node's disk.
        "storageBytes": view
            .epoch
            .and_then(|epoch| inventory::local_storage_bytes(runtime, &view.id, epoch)),
    })
}

fn known_class(runtime: &RuntimeManager, class: &str) -> Result<(), Refusal> {
    if object_class_list(runtime)
        .iter()
        .any(|(known, _)| known == class)
    {
        Ok(())
    } else {
        Err(Box::new(not_found(
            "no such Durable Object class in the deployment",
        )))
    }
}

async fn object_instances(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    class: &str,
) -> HttpReply {
    let query = query_of(&request);
    let limit = match page_limit(&query) {
        Ok(limit) => limit,
        Err(reply) => return *reply,
    };
    if let Err(reply) = known_class(runtime, class) {
        return *reply;
    }
    let Some(bucket) = inventory::bucket() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_bucket",
            "this node has no fleet bucket to list from",
        );
    };
    let page = match inventory::list_cells(
        bucket,
        class,
        query.get("cursor").map(String::as_str),
        limit,
    )
    .await
    {
        Ok(page) => page,
        Err(error) => {
            return refuse(
                StatusCode::BAD_GATEWAY,
                "listing_failed",
                format!("{error:#}"),
            )
        }
    };
    let calls: Vec<_> = page
        .scopes
        .iter()
        .cloned()
        .map(|scope| object_row(app.clone(), runtime.clone(), scope))
        .collect();
    let instances: Vec<Value> = futures_util::stream::iter(calls)
        .buffered(FAN_OUT)
        .collect()
        .await;
    answer(
        StatusCode::OK,
        json!({
            "scope": "fleet",
            "node": node_of(app),
            "class": class,
            "instances": instances,
            "nextCursor": page.next_cursor,
        }),
    )
}

/// One row of an instance page: the owner from the bucket, and what this
/// node knows when it holds the cell.
async fn object_row(app: AppHandle, runtime: RuntimeManager, scope: String) -> Value {
    let id = scope.split_once(':').map_or(scope.as_str(), |(_, id)| id);
    let mut entry = json!({ "id": id, "cell": scope });
    if let Some(bucket) = inventory::bucket() {
        match inventory::cell_owner(bucket, &scope).await {
            Ok(Some(owner)) => {
                entry["owner"] = json!(owner.node);
                entry["epoch"] = json!(owner.epoch);
            }
            Ok(None) => {
                entry["owner"] = Value::Null;
                entry["epoch"] = Value::Null;
            }
            Err(error) => entry["error"] = json!(format!("{error:#}")),
        }
    }
    // What only the node that holds the cell knows: its alarm and when it
    // last ran. Other nodes leave it out.
    if let Some(IntrospectAnswer::Cells(views)) =
        app.introspect(IntrospectQuery::Cell(scope.clone())).await
    {
        if let Some(view) = views.first().filter(|view| view.epoch.is_some()) {
            entry["held"] = cell_view_json(view, &runtime);
        }
    }
    entry
}

async fn object_instance(
    app: &AppHandle,
    runtime: &RuntimeManager,
    class: &str,
    id: &str,
) -> HttpReply {
    if let Err(reply) = known_class(runtime, class) {
        return *reply;
    }
    let scope = format!("{class}:{id}");
    if !celld_logic::cell::valid_cell_scope(&scope) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid_instance",
            "not a well-formed instance id",
        );
    }
    let Some(bucket) = inventory::bucket() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_bucket",
            "this node has no fleet bucket to read from",
        );
    };
    let owner = match inventory::cell_owner(bucket, &scope).await {
        Ok(Some(owner)) => owner,
        Ok(None) => return not_found("no such instance: it never wrote"),
        Err(error) => return refuse(StatusCode::BAD_GATEWAY, "read_failed", format!("{error:#}")),
    };
    let mut entry = json!({
        "scope": "fleet",
        "node": node_of(app),
        "class": class,
        "id": id,
        "cell": scope,
        "owner": owner.node,
        "epoch": owner.epoch,
    });
    match inventory::cell_storage(bucket, &scope).await {
        Ok(storage) => {
            entry["storage"] = json!({
                "bytes": storage.bytes,
                "objects": storage.objects,
                "lastWriteAt": storage.last_modified_ms,
            });
        }
        Err(error) => entry["storageError"] = json!(format!("{error:#}")),
    }
    if let Some(IntrospectAnswer::Cells(views)) =
        app.introspect(IntrospectQuery::Cell(scope.clone())).await
    {
        if let Some(view) = views.first().filter(|view| view.epoch.is_some()) {
            entry["held"] = cell_view_json(view, runtime);
        }
    }
    answer(StatusCode::OK, entry)
}

async fn object_held(
    request: Request<Incoming>,
    app: &AppHandle,
    runtime: &RuntimeManager,
    class: &str,
) -> HttpReply {
    let query = query_of(&request);
    let limit = match page_limit(&query) {
        Ok(limit) => limit,
        Err(reply) => return *reply,
    };
    if let Err(reply) = known_class(runtime, class) {
        return *reply;
    }
    let after = query.get("cursor").cloned();
    let views = match app
        .introspect(IntrospectQuery::Held {
            class: class.to_string(),
            after,
            limit: limit + 1,
        })
        .await
    {
        Some(IntrospectAnswer::Cells(views)) => views,
        _ => {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "node_unavailable",
                "the node is stopping",
            )
        }
    };
    let more = views.len() > limit;
    let page = &views[..views.len().min(limit)];
    answer(
        StatusCode::OK,
        json!({
            "scope": "node",
            "node": node_of(app),
            "class": class,
            "instances": page
                .iter()
                .map(|view| {
                    let mut entry = cell_view_json(view, runtime);
                    entry["id"] = json!(view.id.split_once(':').map_or(view.id.as_str(), |(_, id)| id));
                    entry["cell"] = json!(view.id);
                    entry
                })
                .collect::<Vec<_>>(),
            "nextCursor": if more { page.last().map(|view| view.id.clone()) } else { None },
        }),
    )
}
