// Fork addition (tlthiem/celld). Apache-2.0 license.

//! What a deployment runs besides HTTP: cron triggers, queues, workflows and
//! Durable Object classes, as the node's `/introspect/` routes list them.
//!
//! The inventory is derived once, when a generation is built, from the same
//! loaded deployments the generation is built from. The routes themselves
//! are in the binary (`main/introspect.rs`), because they dispatch calls to
//! cells.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Serialize;

use crate::bucket::Bucket;
use crate::fleet::LoadedDeployment;

static BUCKET: OnceLock<Bucket> = OnceLock::new();

/// Give the introspection and rollout routes the fleet bucket. Called once
/// at startup by a node that has one.
pub fn install_bucket(bucket: Bucket) {
    let _ = BUCKET.set(bucket);
}

/// The fleet bucket, on a node that serves from one.
pub fn bucket() -> Option<&'static Bucket> {
    BUCKET.get()
}

/// Everything a generation runs, by script.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Inventory {
    pub scripts: Vec<ScriptInventory>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScriptInventory {
    pub script: String,
    pub version: String,
    /// The script the fleet pointer names. Only its cron triggers run.
    pub primary: bool,
    pub crons: Vec<String>,
    pub queue_producers: Vec<QueueProducer>,
    pub queue_consumers: Vec<crate::protocol::QueueConsumerConfig>,
    pub workflows: Vec<Workflow>,
    pub durable_objects: Vec<DurableObjectClass>,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueueProducer {
    pub binding: String,
    pub queue: String,
    pub delivery_delay: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Workflow {
    pub name: String,
    pub binding: String,
    pub class: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DurableObjectClass {
    pub class: String,
    /// A class celld supplies: a D1 database, a KV namespace, a queue, a
    /// workflow.
    pub reserved: bool,
}

impl Inventory {
    pub fn of(primary: &LoadedDeployment, cohosted: &[LoadedDeployment]) -> Self {
        let script = |deployment: &LoadedDeployment, primary: bool| ScriptInventory {
            script: deployment.script_name.clone(),
            version: deployment.version.clone(),
            primary,
            // A service-binding target's schedule never runs here.
            crons: if primary {
                deployment.crons.clone()
            } else {
                Vec::new()
            },
            queue_producers: deployment
                .options
                .queue_bindings
                .iter()
                .map(|binding| QueueProducer {
                    binding: binding.environment.clone(),
                    queue: binding.queue.clone(),
                    delivery_delay: binding.delivery_delay,
                })
                .collect(),
            queue_consumers: deployment.options.queue_consumers.clone(),
            workflows: deployment
                .options
                .workflow_bindings
                .iter()
                .map(|binding| Workflow {
                    name: binding.workflow.clone(),
                    binding: binding.environment.clone(),
                    class: binding.class.clone(),
                })
                .collect(),
            durable_objects: deployment
                .options
                .do_classes
                .iter()
                .map(|class| DurableObjectClass {
                    class: class.clone(),
                    reserved: crate::deploy::is_reserved_class(class),
                })
                .collect(),
        };
        Self {
            scripts: std::iter::once(script(primary, true))
                .chain(cohosted.iter().map(|deployment| script(deployment, false)))
                .collect(),
        }
    }

    /// Every queue the deployment names: produced to, consumed, or used as
    /// a dead-letter queue. Sorted.
    pub fn queues(&self) -> Vec<QueueRoles> {
        fn roles<'a>(
            queues: &'a mut BTreeMap<String, QueueRoles>,
            name: &str,
        ) -> &'a mut QueueRoles {
            queues
                .entry(name.to_string())
                .or_insert_with(|| QueueRoles {
                    queue: name.to_string(),
                    ..QueueRoles::default()
                })
        }
        let mut queues = BTreeMap::new();
        for script in &self.scripts {
            for producer in &script.queue_producers {
                roles(&mut queues, &producer.queue)
                    .producers
                    .push(QueueProducerRef {
                        script: script.script.clone(),
                        binding: producer.binding.clone(),
                    });
            }
            for consumer in &script.queue_consumers {
                let entry = roles(&mut queues, &consumer.queue);
                entry.consumer_script = Some(script.script.clone());
                entry.dead_letter_queue = consumer.dead_letter_queue.clone();
                if let Some(dead) = &consumer.dead_letter_queue {
                    roles(&mut queues, dead)
                        .dead_letter_for
                        .insert(consumer.queue.clone());
                }
            }
        }
        queues.into_values().collect()
    }

    /// The script that declares the workflow `name`, with its binding.
    pub fn workflow(&self, name: &str) -> Option<(&ScriptInventory, &Workflow)> {
        self.scripts.iter().find_map(|script| {
            script
                .workflows
                .iter()
                .find(|workflow| workflow.name == name)
                .map(|workflow| (script, workflow))
        })
    }
}

/// What a deployment does with one queue.
#[derive(Clone, Debug, Default, Serialize)]
pub struct QueueRoles {
    pub queue: String,
    pub producers: Vec<QueueProducerRef>,
    pub consumer_script: Option<String>,
    pub dead_letter_queue: Option<String>,
    /// The queues whose exhausted messages arrive here.
    pub dead_letter_for: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueueProducerRef {
    pub script: String,
    pub binding: String,
}

/// The cell of one workflow instance.
pub fn workflow_instance_scope(script: &str, workflow: &str, instance: &str) -> String {
    workflow_cell_scope(script, &format!("{workflow}/{instance}"))
}

/// The cell that indexes the instances of one workflow. The name cannot be
/// an instance: a workflow name does not start with a dot.
pub fn workflow_index_scope(script: &str, workflow: &str) -> String {
    workflow_cell_scope(script, &format!(".index/{workflow}"))
}

fn workflow_cell_scope(script: &str, name: &str) -> String {
    let class = crate::deploy::workflow_class(script);
    let namespace = crate::engine_api::namespace_key(script, &class);
    let id = crate::engine_api::durable_object_id_for_name(&namespace, name);
    format!("{class}:{}", crate::engine_api::durable_object_id_hex(&id))
}

// ---- Durable Object instances, from the bucket ---------------------------

/// One page of the instances of a class, in the store's key order.
pub struct CellPage {
    pub scopes: Vec<String>,
    /// Pass it back to continue. `None` at the end of the listing.
    pub next_cursor: Option<String>,
}

/// List up to `limit` instances of `class` from the bucket: one LIST
/// request. A cursor is the last scope of the previous page, or
/// `token:<page token>` on a store that cannot resume by name.
pub async fn list_cells(
    bucket: &Bucket,
    class: &str,
    cursor: Option<&str>,
    limit: usize,
) -> anyhow::Result<CellPage> {
    let prefix = format!("cells/{class}:");
    let by_token = bucket.backend() == crate::bucket::StorageBackend::Azure;
    let (after, token) = match cursor {
        Some(cursor) => match cursor.strip_prefix("token:") {
            Some(token) => (None, Some(token.to_string())),
            None => {
                anyhow::ensure!(
                    celld_logic::cell::valid_cell_scope(cursor)
                        && cursor.starts_with(&format!("{class}:")),
                    "the cursor does not name an instance of {class}"
                );
                (Some(cursor.to_string()), None)
            }
        },
        None => (None, None),
    };
    let start_after = after.as_deref().map(|scope| format!("cells/{scope}"));
    // One more than asked: a page that resumes by name repeats the child it
    // resumed from.
    let page = bucket
        .common_prefixes_page(&prefix, start_after.as_deref(), token, limit + 1)
        .await?;
    let mut scopes: Vec<String> = page
        .prefixes
        .into_iter()
        .filter_map(|prefix| prefix.strip_prefix("cells/").map(str::to_string))
        // The scope charset is the engine's storage fence: a prefix that
        // fails it was not written by a celld node.
        .filter(|scope| celld_logic::cell::valid_cell_scope(scope))
        .filter(|scope| after.as_deref() != Some(scope.as_str()))
        .filter(|scope| {
            scope
                .split_once(':')
                .is_some_and(|(cell_class, _)| cell_class == class)
        })
        .collect();
    let cut = scopes.len() > limit;
    scopes.truncate(limit);
    let next_cursor = match (&page.page_token, cut, by_token) {
        (Some(token), false, true) => Some(format!("token:{token}")),
        // A cut page on a store without resume-by-name cannot continue
        // exactly; the caller asks for a page the store can fill.
        (_, true, true) => anyhow::bail!("this store lists at most {limit} instances a page"),
        (Some(_), _, false) | (None, true, false) => scopes.last().cloned(),
        (None, false, _) => None,
    };
    Ok(CellPage {
        scopes,
        next_cursor,
    })
}

/// Count the instances of `class`, reading at most `cap` of them. The flag
/// says whether the count is exact.
pub async fn count_cells(
    bucket: &Bucket,
    class: &str,
    cap: usize,
) -> anyhow::Result<(usize, bool)> {
    let mut count = 0;
    let mut cursor: Option<String> = None;
    loop {
        let page = list_cells(bucket, class, cursor.as_deref(), 1000).await?;
        count += page.scopes.len();
        match page.next_cursor {
            None => return Ok((count, true)),
            Some(_) if count >= cap => return Ok((count, false)),
            Some(next) => cursor = Some(next),
        }
    }
}

/// The ownership record of a cell: the node that owns it, and its epoch.
pub struct CellOwner {
    /// `None` for a released record: no node owns the cell.
    pub node: Option<String>,
    pub epoch: u64,
}

pub async fn cell_owner(bucket: &Bucket, scope: &str) -> anyhow::Result<Option<CellOwner>> {
    #[derive(serde::Deserialize)]
    struct Wire {
        #[serde(default)]
        node: String,
        #[serde(default)]
        epoch: u64,
    }
    let Some((body, _)) = bucket.get(&format!("cells/{scope}/own.json")).await? else {
        return Ok(None);
    };
    let wire: Wire = serde_json::from_slice(&body)?;
    Ok(Some(CellOwner {
        node: (!wire.node.is_empty()).then_some(wire.node),
        epoch: wire.epoch,
    }))
}

/// What a cell holds in the bucket under its own prefix: its replicated
/// SQLite history. Writes still in a node log are not counted.
pub struct CellStorage {
    pub bytes: u64,
    pub objects: usize,
    /// The newest object, in Unix milliseconds: the last write that reached
    /// the cell's prefix.
    pub last_modified_ms: Option<i64>,
}

pub async fn cell_storage(bucket: &Bucket, scope: &str) -> anyhow::Result<CellStorage> {
    let objects = bucket.list(&format!("cells/{scope}/ltx")).await?;
    Ok(CellStorage {
        bytes: objects.iter().map(|object| object.size).sum::<u64>(),
        objects: objects.len(),
        last_modified_ms: objects
            .iter()
            .map(|object| object.last_modified.timestamp_millis())
            .max(),
    })
}

/// The size of a cell's SQLite files on this node's disk, when it has
/// them: the database and its write-ahead log.
// An operator's read of two file sizes. It decides nothing, so it stays
// outside the injected filesystem the storage paths go through.
#[allow(clippy::disallowed_methods)]
pub fn local_storage_bytes(
    runtime: &crate::cell_runtime::CellRuntime,
    cell: &str,
    epoch: u64,
) -> Option<u64> {
    let database = runtime.db_path(cell, epoch);
    let size = std::fs::metadata(&database).ok()?.len();
    let mut wal = database.into_os_string();
    wal.push("-wal");
    Some(size + std::fs::metadata(wal).map_or(0, |meta| meta.len()))
}
