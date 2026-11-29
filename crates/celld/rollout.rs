// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Gradual deployments: the canary in the fleet pointer, the moves an
//! operator makes with it, and the request counters a canary is judged by.
//!
//! `deploy/current.json` names the stable version. With a `canary` member it
//! also names a second deployment of the same script and its share. Every
//! node reads the same pointer, builds both versions and derives the same
//! split from it (`celld_logic::rollout`), so the fleet needs no message to
//! agree which version serves a request or runs a Durable Object.
//!
//! Three moves change the pointer, each with one conditional write:
//!
//! - **set**: name a canary version and its share, or move the share.
//! - **promote**: the canary becomes the stable version at 100%.
//! - **abort**: the canary leaves; the stable version serves everything.
//!
//! A plain `celld deploy` writes a pointer without a canary, so it ends a
//! gradual deployment in favour of the version it deploys.
//!
//! None of this touches a lease, an ownership record or an epoch. A cell
//! that changes version restarts its runtime in place, at the epoch it has.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context};
use serde::Serialize;

use crate::bucket::Bucket;
use crate::fleet::CURRENT_POINTER_KEY;
use crate::protocol::{CanaryPointer, DeployPointer, Manifest, Rollout};

/// A header or cookie name an operator may name as the sticky key.
fn valid_key_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// What to set. `None` leaves a member as the pointer has it.
#[derive(Clone, Debug, Default)]
pub struct CanaryRequest {
    /// The version to make the canary. Without it the request moves the
    /// share of the canary the pointer already names.
    pub version: Option<String>,
    pub percent: f64,
    /// `Some(None)` clears the name.
    pub key_header: Option<Option<String>>,
    pub key_cookie: Option<Option<String>>,
}

async fn read(bucket: &Bucket) -> anyhow::Result<(DeployPointer, String)> {
    let (body, token) = bucket
        .get(CURRENT_POINTER_KEY)
        .await?
        .context("the fleet has no deployment yet: run `celld deploy` first")?;
    let pointer: DeployPointer =
        serde_json::from_slice(&body).with_context(|| format!("decode {CURRENT_POINTER_KEY}"))?;
    Ok((pointer, token))
}

/// The pointer as it is now.
pub async fn pointer(bucket: &Bucket) -> anyhow::Result<DeployPointer> {
    Ok(read(bucket).await?.0)
}

async fn write(bucket: &Bucket, pointer: &DeployPointer, token: &str) -> anyhow::Result<()> {
    let body = serde_json::to_vec_pretty(pointer)?;
    match bucket
        .put_cas(CURRENT_POINTER_KEY, body, Some(token))
        .await?
    {
        Some(_) => Ok(()),
        None => bail!(
            "the deployment pointer changed while this ran: another deploy or rollout step \
             landed first; read the state again and repeat the step if it still applies"
        ),
    }
}

fn script_of(pointer: &DeployPointer) -> anyhow::Result<&str> {
    pointer
        .script_name
        .as_deref()
        .context("the deployment pointer names no script; deploy again with this celld")
}

async fn manifest(bucket: &Bucket, script: &str, version: &str) -> anyhow::Result<Manifest> {
    anyhow::ensure!(
        !version.is_empty()
            && version.len() <= 64
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "{version:?} is not a deployment version"
    );
    let key = format!("deploy/{script}/{version}/manifest.json");
    let (body, _) = bucket.get(&key).await?.with_context(|| {
        format!("version {version} of {script} is not in the bucket: deploy it first")
    })?;
    let manifest: Manifest =
        serde_json::from_slice(&body).with_context(|| format!("decode {key}"))?;
    anyhow::ensure!(
        manifest.script_name == script && manifest.version == version,
        "{key} describes {} {}",
        manifest.script_name,
        manifest.version
    );
    crate::protocol::validate_required_features(&manifest.required_features)?;
    Ok(manifest)
}

/// Name a canary and its share, or move the share of the current one.
pub async fn set_canary(
    bucket: &Bucket,
    request: CanaryRequest,
    now_ms: u64,
) -> anyhow::Result<DeployPointer> {
    let threshold = celld_logic::rollout::threshold_of_percent(request.percent)
        .context("percent is a number from 0 through 100")?;
    // What the threshold stands for, so the pointer and every node agree.
    let percent = f64::from(threshold) / 100.0;
    for name in [&request.key_header, &request.key_cookie]
        .into_iter()
        .flatten()
        .flatten()
    {
        anyhow::ensure!(
            valid_key_name(name),
            "{name:?} is not a header or cookie name"
        );
    }
    let (mut pointer, token) = read(bucket).await?;
    let script = script_of(&pointer)?.to_string();
    let current = pointer.canary.take();
    let version = match (&request.version, &current) {
        (Some(version), _) => version.clone(),
        (None, Some(current)) => current.version.clone(),
        (None, None) => bail!("no gradual deployment is running: name the version to start one"),
    };
    anyhow::ensure!(
        version != pointer.version,
        "version {version} is the stable version already"
    );
    let same = current
        .as_ref()
        .filter(|current| current.version == version);
    if same.is_none() {
        // A version nobody uploaded would leave every node failing to build
        // the canary, so it is refused here.
        manifest(bucket, &script, &version).await?;
    }
    pointer.canary = Some(CanaryPointer {
        prefix: format!("deploy/{script}/{version}"),
        version,
        percent,
        key_header: match request.key_header {
            Some(name) => name,
            None => same.and_then(|current| current.key_header.clone()),
        },
        key_cookie: match request.key_cookie {
            Some(name) => name,
            None => same.and_then(|current| current.key_cookie.clone()),
        },
        started_ms: same.map_or(now_ms, |current| current.started_ms),
        updated_ms: now_ms,
    });
    write(bucket, &pointer, &token).await?;
    Ok(pointer)
}

/// End the gradual deployment: the stable version serves everything.
pub async fn abort(bucket: &Bucket) -> anyhow::Result<DeployPointer> {
    let (mut pointer, token) = read(bucket).await?;
    anyhow::ensure!(
        pointer.canary.take().is_some(),
        "no gradual deployment is running"
    );
    write(bucket, &pointer, &token).await?;
    Ok(pointer)
}

/// The canary becomes the stable version.
///
/// The same order a deploy writes in: the queue consumer attachments, the
/// script's named pointer, then the fleet pointer, which is the commit. A
/// step that fails before the commit leaves the fleet on the old stable
/// version, with the canary still at its share.
pub async fn promote(bucket: &Bucket) -> anyhow::Result<DeployPointer> {
    let (mut pointer, token) = read(bucket).await?;
    let canary = pointer
        .canary
        .take()
        .context("no gradual deployment is running")?;
    let script = script_of(&pointer)?.to_string();
    let manifest = manifest(bucket, &script, &canary.version).await?;
    let attachments = crate::deploy::prepare_queue_attachments(bucket, &manifest).await?;
    crate::deploy::publish_queue_attachments(bucket, &manifest, &canary.prefix, attachments)
        .await?;
    pointer.version = canary.version;
    pointer.prefix = canary.prefix;
    pointer.rollout = Rollout { percent: 100 };
    let named = DeployPointer {
        canary: None,
        ..pointer.clone()
    };
    crate::deploy::put_pointer(
        bucket,
        &format!("deploy/{script}/current.json"),
        serde_json::to_vec_pretty(&named)?,
    )
    .await?;
    write(bucket, &pointer, &token).await?;
    Ok(pointer)
}

// ---- request counters by version ----------------------------------------

/// Upper bounds of the latency buckets, in milliseconds. A last bucket
/// without a bound follows.
pub const LATENCY_BOUNDS_MS: [u64; 14] = [
    1, 2, 5, 10, 20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 10_000, 30_000,
];

/// How many versions a node keeps counters for. A node sees two at a time
/// and a few more over a day of deployments.
const VERSIONS_KEPT: usize = 8;

/// Public requests one version answered on this node since it started.
#[derive(Default)]
pub struct VersionStats {
    requests: AtomicU64,
    /// Requests answered 5xx, and requests the Worker failed.
    errors: AtomicU64,
    status: [AtomicU64; 5],
    latency: [AtomicU64; LATENCY_BOUNDS_MS.len() + 1],
    latency_sum_ms: AtomicU64,
    /// Order of first use, to forget the oldest version.
    seen: AtomicU64,
}

static STATS: Mutex<BTreeMap<String, Arc<VersionStats>>> = Mutex::new(BTreeMap::new());
static SEEN: AtomicU64 = AtomicU64::new(0);

/// The counters of a version, created at its first request.
pub fn stats(version: &str) -> Arc<VersionStats> {
    let mut all = STATS.lock().expect("version stats poisoned");
    if let Some(stats) = all.get(version) {
        return stats.clone();
    }
    if all.len() >= VERSIONS_KEPT {
        let oldest = all
            .iter()
            .min_by_key(|(_, stats)| stats.seen.load(Ordering::Relaxed))
            .map(|(version, _)| version.clone());
        if let Some(oldest) = oldest {
            all.remove(&oldest);
        }
    }
    let stats = Arc::new(VersionStats::default());
    stats
        .seen
        .store(SEEN.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
    all.insert(version.to_string(), stats.clone());
    stats
}

impl VersionStats {
    /// Count one answered request: its status, and the time to its response
    /// head.
    pub fn record(&self, status: u16, elapsed: std::time::Duration) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if status >= 500 {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        let class = usize::from((status / 100).clamp(1, 5)) - 1;
        self.status[class].fetch_add(1, Ordering::Relaxed);
        let ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        let slot = LATENCY_BOUNDS_MS
            .iter()
            .position(|bound| ms <= *bound)
            .unwrap_or(LATENCY_BOUNDS_MS.len());
        self.latency[slot].fetch_add(1, Ordering::Relaxed);
        self.latency_sum_ms.fetch_add(ms, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> VersionSnapshot {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        VersionSnapshot {
            requests: load(&self.requests),
            errors: load(&self.errors),
            status: StatusCounts {
                s1xx: load(&self.status[0]),
                s2xx: load(&self.status[1]),
                s3xx: load(&self.status[2]),
                s4xx: load(&self.status[3]),
                s5xx: load(&self.status[4]),
            },
            latency_ms: Latency {
                bounds: LATENCY_BOUNDS_MS.to_vec(),
                counts: self.latency.iter().map(load).collect(),
                sum: load(&self.latency_sum_ms),
            },
        }
    }
}

/// The counters of one version, as `/rollout` reports them. They add up
/// across nodes: sum each member, bucket by bucket.
#[derive(Clone, Debug, Serialize)]
pub struct VersionSnapshot {
    pub requests: u64,
    pub errors: u64,
    pub status: StatusCounts,
    pub latency_ms: Latency,
}

#[derive(Clone, Debug, Serialize)]
pub struct StatusCounts {
    #[serde(rename = "1xx")]
    pub s1xx: u64,
    #[serde(rename = "2xx")]
    pub s2xx: u64,
    #[serde(rename = "3xx")]
    pub s3xx: u64,
    #[serde(rename = "4xx")]
    pub s4xx: u64,
    #[serde(rename = "5xx")]
    pub s5xx: u64,
}

/// A histogram of the time to the response head. `counts` has one more
/// entry than `bounds`: the requests slower than the last bound.
#[derive(Clone, Debug, Serialize)]
pub struct Latency {
    pub bounds: Vec<u64>,
    pub counts: Vec<u64>,
    pub sum: u64,
}

/// Every version this node has counted requests for.
pub fn all_stats() -> Vec<(String, VersionSnapshot)> {
    STATS
        .lock()
        .expect("version stats poisoned")
        .iter()
        .map(|(version, stats)| (version.clone(), stats.snapshot()))
        .collect()
}

// ---- what a node last concluded about the canary --------------------------

/// The canary a node could not build, so an operator sees why a share of
/// the traffic is not served by it there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CanaryFailure {
    pub version: String,
    pub prefix: String,
    pub error: String,
}

static FAILURE: Mutex<Option<CanaryFailure>> = Mutex::new(None);

pub fn set_failure(failure: Option<CanaryFailure>) {
    *FAILURE.lock().expect("canary failure poisoned") = failure;
}

pub fn failure() -> Option<CanaryFailure> {
    FAILURE.lock().expect("canary failure poisoned").clone()
}

// ---- `celld deployment` ---------------------------------------------------

const CLI_HELP: &str = "celld deployment — the gradual deployment of a fleet

USAGE:
  celld deployment status              Show the stable version and the canary
  celld deployment canary PERCENT [--version ID] [--key-header NAME] [--key-cookie NAME]
                                       Start a canary, or move its share
  celld deployment promote             The canary becomes the stable version
  celld deployment abort               Remove the canary

A canary is a second deployment of the fleet's script that serves PERCENT
of the requests and runs PERCENT of the Durable Object instances. Upload
one with `celld deploy --canary PERCENT`, or name a version that is in the
bucket with --version.

One client stays on one version: the key is the request header
x-celld-version-key, then the header or the cookie named here, then the
client address. A request with the header `x-celld-version: canary`
(or `stable`, or a version id) is served by that version.

These commands write the deployment pointer in the bucket. Nodes follow at
their next poll (CELLD_DEPLOY_POLL_S, default 30 s); `POST /reload` on a
node's internal listener makes it look now.

OPTIONS:
  --json              Print the pointer as JSON
";

/// `celld deployment`: the same moves as the node's `/deployment` routes,
/// written to the bucket by the operator's own credentials.
// The CLI reads the wall clock for the pointer's timestamps.
#[allow(clippy::disallowed_methods)]
pub async fn run_cli(arguments: Vec<String>) -> anyhow::Result<()> {
    use crate::cli_output::{Format, Output};

    let mut arguments = arguments.into_iter();
    let verb = arguments.next();
    let mut fleet = crate::cli_options::FleetFlags::default();
    let mut json = false;
    let mut percent = None;
    let mut request = CanaryRequest::default();
    while let Some(argument) = arguments.next() {
        let mut value = |flag: &str| {
            arguments
                .next()
                .with_context(|| format!("{flag} requires a value"))
        };
        match argument.as_str() {
            "-h" | "--help" => {
                return Output::new(Format::Text)
                    .help(&format!("{CLI_HELP}{}\n", crate::cli_options::FLEET_HELP));
            }
            "--json" => json = true,
            "--version" => request.version = Some(value("--version")?),
            "--key-header" => {
                let name = value("--key-header")?;
                request.key_header = Some((!name.is_empty()).then_some(name));
            }
            "--key-cookie" => {
                let name = value("--key-cookie")?;
                request.key_cookie = Some((!name.is_empty()).then_some(name));
            }
            other => {
                if fleet.consume(other, &mut value)? {
                    continue;
                }
                if other.starts_with('-') || percent.is_some() {
                    bail!("unknown argument for `celld deployment`: {other}");
                }
                percent = Some(
                    other
                        .trim_end_matches('%')
                        .parse::<f64>()
                        .with_context(|| format!("{other:?} is not a percentage"))?,
                );
            }
        }
    }
    let Some(verb) = verb.filter(|verb| !matches!(verb.as_str(), "-h" | "--help" | "help")) else {
        return Output::new(Format::Text)
            .help(&format!("{CLI_HELP}{}\n", crate::cli_options::FLEET_HELP));
    };
    let bucket = fleet.resolve("celld deployment")?.open().await?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let pointer = match verb.as_str() {
        "status" => pointer(&bucket).await?,
        "canary" => {
            request.percent =
                percent.context("celld deployment canary needs a percentage, such as 10")?;
            set_canary(&bucket, request, now_ms).await?
        }
        "promote" => promote(&bucket).await?,
        "abort" => abort(&bucket).await?,
        other => bail!("unknown `celld deployment` command: {other}"),
    };
    let mut out = Output::new(if json { Format::Json } else { Format::Text });
    out.row(&PointerRow(pointer))?;
    out.finish()
}

struct PointerRow(DeployPointer);

impl crate::cli_output::Record for PointerRow {
    fn json(&self) -> serde_json::Value {
        serde_json::to_value(&self.0).unwrap_or(serde_json::Value::Null)
    }

    fn text(&self) -> std::borrow::Cow<'_, str> {
        let pointer = &self.0;
        let script = pointer.script_name.as_deref().unwrap_or("?");
        std::borrow::Cow::Owned(match &pointer.canary {
            None => format!("{script}: {} at 100%", pointer.version),
            Some(canary) => format!(
                "{script}: stable {} at {}%, canary {} at {}%",
                pointer.version,
                100.0 - canary.percent,
                canary.version,
                canary.percent
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_request_lands_in_the_first_bucket_that_holds_it() {
        let stats = VersionStats::default();
        stats.record(200, Duration::from_micros(300));
        stats.record(204, Duration::from_millis(1));
        stats.record(404, Duration::from_millis(3));
        stats.record(503, Duration::from_millis(250));
        stats.record(500, Duration::from_secs(90));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 5);
        assert_eq!(snapshot.errors, 2);
        assert_eq!(snapshot.status.s2xx, 2);
        assert_eq!(snapshot.status.s4xx, 1);
        assert_eq!(snapshot.status.s5xx, 2);
        let counts = &snapshot.latency_ms.counts;
        assert_eq!(counts.len(), LATENCY_BOUNDS_MS.len() + 1);
        // 0 ms and 1 ms: at most 1 ms. 3 ms: at most 5. 250 ms: at most 500.
        assert_eq!(counts[0], 2);
        assert_eq!(counts[2], 1);
        assert_eq!(counts[8], 1);
        // Slower than the last bound.
        assert_eq!(counts[LATENCY_BOUNDS_MS.len()], 1);
        assert_eq!(counts.iter().sum::<u64>(), snapshot.requests);
        assert_eq!(snapshot.latency_ms.sum, 1 + 3 + 250 + 90_000);
    }

    #[test]
    fn the_oldest_version_is_forgotten() {
        for index in 0..VERSIONS_KEPT + 3 {
            stats(&format!("forget-{index:02}")).record(200, Duration::ZERO);
        }
        let kept: Vec<String> = all_stats()
            .into_iter()
            .map(|(version, _)| version)
            .filter(|version| version.starts_with("forget-"))
            .collect();
        assert!(kept.len() <= VERSIONS_KEPT);
        assert!(kept.contains(&format!("forget-{:02}", VERSIONS_KEPT + 2)));
        assert!(!kept.contains(&"forget-00".to_string()));
    }

    #[test]
    fn a_sticky_key_name_is_a_header_or_cookie_token() {
        for good in ["x-user-id", "session", "__Host-sid", "a.b"] {
            assert!(valid_key_name(good), "{good}");
        }
        for bad in ["", "two words", "a=b", "semi;colon", &"x".repeat(129)] {
            assert!(!valid_key_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_pointer_without_a_canary_reads_and_writes_as_before() {
        let old = r#"{"script_name":"app","version":"aaaa","prefix":"deploy/app/aaaa","rollout":{"percent":100}}"#;
        let pointer: DeployPointer = serde_json::from_str(old).unwrap();
        assert!(pointer.canary.is_none());
        assert!(!serde_json::to_string(&pointer).unwrap().contains("canary"));
        // What a node before this release does with the member: it has no
        // field for it, and serde skips what it does not know.
        #[derive(serde::Deserialize)]
        struct Before {
            version: String,
        }
        let with = r#"{"script_name":"app","version":"aaaa","prefix":"deploy/app/aaaa","rollout":{"percent":100},
            "canary":{"version":"bbbb","prefix":"deploy/app/bbbb","percent":12.5,"started_ms":1,"updated_ms":2}}"#;
        assert_eq!(
            serde_json::from_str::<Before>(with).unwrap().version,
            "aaaa"
        );
        let pointer: DeployPointer = serde_json::from_str(with).unwrap();
        let canary = pointer.canary.unwrap();
        assert_eq!((canary.version.as_str(), canary.percent), ("bbbb", 12.5));
        assert_eq!((canary.key_header, canary.key_cookie), (None, None));
    }
}
