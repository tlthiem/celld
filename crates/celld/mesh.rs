// Fork addition (tlthiem/celld). Apache-2.0 license.

// The peer transport is real-wire code outside the Actor execution domain:
// it reads the wall clock for nothing, but it resolves names and owns
// process-wide transport state.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

//! The mesh: a node's region label, and the encrypted peer transport.
//!
//! # Region
//!
//! `--node-region` / `CELLD_REGION` names the failure domain a node runs in.
//! The label is published in the lease and read by placement and by the
//! durability spread ([`celld_logic::region`]).
//!
//! # Peer transport
//!
//! A node with `--peer-listen` serves the fleet-authenticated peer routes
//! on a second listener that speaks TLS 1.3, and dials every peer that
//! publishes one over TLS. The trust chain has no certificate authority, no
//! system roots and no host name. It has two links, and both come from the
//! bucket:
//!
//! - **The fleet proof.** Each process creates a key pair and a self-signed
//!   certificate at startup; the key never leaves memory. The certificate
//!   carries an HMAC under the fleet secret (`fleet/peer-auth.json`) over
//!   the node id and the SHA-256 of the certificate's SubjectPublicKeyInfo.
//!   A dialer recomputes it for the node it means to reach and refuses a
//!   certificate without it. So only a process that read the fleet secret
//!   can answer as that node, and the handshake proves it holds the key.
//! - **The lease fingerprint.** The node publishes the SubjectPublicKeyInfo
//!   hash (`peer_spki_sha256`) and its peer address (`peer_addr`) in its
//!   lease. While that lease is live, a dialer accepts only the published
//!   key: a second process that answers under the node's id is refused, and
//!   the dialer reads the lease again.
//!
//! The fingerprint cannot be the only link. A restarting node serves seal
//! and tail requests for its follower fragments before it installs its
//! lease, so that a fleet that restarts together can recover acknowledged
//! writes (guarantees.md, "The takeover recovery gate"). In that window the
//! lease still holds the fingerprint of the process that exited. Once that
//! lease has expired it describes no running process, and a dialer accepts
//! the node on its fleet proof alone.
//!
//! The lease `addr` stays the plain internal address for peers without a
//! peer listener. The TLS route is chosen at dial time from the node id, so
//! no address that only this process understands reaches the core or the
//! wire.

use anyhow::{anyhow, Context};
use celld_logic::region::SpreadSetting;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// ── Region ──────────────────────────────────────────────────────────────────

struct NodeMesh {
    region: Option<&'static str>,
    spread: SpreadSetting,
    tls_scope: TlsScope,
}

/// `CELLD_PEER_TLS`: which peers this node reaches through their TLS peer
/// listeners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsScope {
    /// Every peer that has one.
    All,
    /// Only peers outside this node's region. A peer with this node's label
    /// is dialed at its internal address, as in a fleet without peer
    /// listeners: the operator states that a region is one private network.
    CrossRegion,
}

impl TlsScope {
    pub fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::CrossRegion => "cross-region",
        }
    }
}

/// Parse `CELLD_PEER_TLS`. Unset selects `all`.
pub fn tls_scope_from_environment() -> anyhow::Result<TlsScope> {
    match crate::env_vars::value("CELLD_PEER_TLS")?.as_deref() {
        None | Some("all") => Ok(TlsScope::All),
        Some("cross-region") => Ok(TlsScope::CrossRegion),
        Some(value) => Err(anyhow!(
            "CELLD_PEER_TLS must be all or cross-region, not {value:?}"
        )),
    }
}

static NODE: OnceLock<NodeMesh> = OnceLock::new();

/// Record this process's region label and spread setting. Called once at
/// node startup, before the first lease is published.
pub fn install_node(
    region: Option<String>,
    spread: SpreadSetting,
    tls_scope: TlsScope,
) -> anyhow::Result<()> {
    if let Some(region) = &region {
        validate_region(region)?;
    }
    anyhow::ensure!(
        !(tls_scope == TlsScope::CrossRegion && region.is_none()),
        "CELLD_PEER_TLS=cross-region needs a region label: set --node-region or CELLD_REGION"
    );
    anyhow::ensure!(
        !(spread == SpreadSetting::Region && region.is_none()),
        "CELLD_DURABILITY_SPREAD=region needs a region label: set --node-region or CELLD_REGION"
    );
    NODE.set(NodeMesh {
        // One label for the life of the process; the core's configuration
        // is `Copy` and borrows it.
        region: region.map(|region| &*Box::leak(region.into_boxed_str())),
        spread,
        tls_scope,
    })
    .map_err(|_| anyhow!("the node mesh settings are already installed"))
}

/// The settings of an operator command (`celld diagnose`, `celld d1`,
/// `celld kv`, `celld queue`). It dials every peer listener, unless it runs
/// beside a node and inherits that node's `CELLD_REGION` and
/// `CELLD_PEER_TLS=cross-region`: then it reaches the nodes of that region
/// at their internal addresses, as the node does.
pub fn install_operator(region: Option<String>) -> anyhow::Result<()> {
    let region = match region {
        Some(region) => Some(region),
        None => crate::env_vars::value("CELLD_REGION")?.map(|region| region.trim().to_string()),
    };
    let scope = match &region {
        Some(_) => tls_scope_from_environment()?,
        None => TlsScope::All,
    };
    if NODE.get().is_none() {
        install_node(region, SpreadSetting::Auto, scope)?;
    }
    enable_tls_dialing();
    Ok(())
}

pub fn validate_region(region: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        celld_logic::region::valid_label(region),
        "the region label {region:?} is not valid: use 1 to 32 lowercase letters, digits or \
         hyphens, with no hyphen at either end"
    );
    Ok(())
}

/// This node's region label, if it has one.
pub fn region() -> Option<&'static str> {
    NODE.get().and_then(|node| node.region)
}

/// The label for a log field or a report: `none` without one.
pub fn region_name() -> &'static str {
    region().unwrap_or("none")
}

pub fn tls_scope() -> TlsScope {
    NODE.get().map_or(TlsScope::All, |node| node.tls_scope)
}

pub fn spread_setting() -> SpreadSetting {
    NODE.get().map_or(SpreadSetting::Auto, |node| node.spread)
}

/// Parse `CELLD_DURABILITY_SPREAD`. Unset selects `auto`.
pub fn spread_from_environment() -> anyhow::Result<SpreadSetting> {
    match crate::env_vars::value("CELLD_DURABILITY_SPREAD")? {
        None => Ok(SpreadSetting::Auto),
        Some(value) => SpreadSetting::parse(&value).ok_or_else(|| {
            anyhow!("CELLD_DURABILITY_SPREAD must be auto, any or region, not {value:?}")
        }),
    }
}

// ── What `/state` reports about the durability spread ──────────────────────

#[derive(Clone, Default)]
struct SpreadStatus {
    spread: &'static str,
    ensemble: Vec<(String, Option<String>)>,
    waiting_for_outside_follower: bool,
}

static SPREAD_STATUS: Mutex<Option<SpreadStatus>> = Mutex::new(None);
static FLEET_PROOFS: AtomicU64 = AtomicU64::new(0);

/// The log tier reports each ensemble decision here.
pub fn report_spread(
    spread: celld_logic::region::Spread,
    ensemble: Vec<(String, Option<String>)>,
    waiting_for_outside_follower: bool,
) {
    *SPREAD_STATUS.lock().unwrap() = Some(SpreadStatus {
        spread: spread.name(),
        ensemble,
        waiting_for_outside_follower,
    });
}

/// One batch was acknowledged on the followers' disks.
pub fn count_fleet_proof() {
    FLEET_PROOFS.fetch_add(1, Ordering::Relaxed);
}

/// The `mesh` object of `/state`.
pub fn state_json() -> serde_json::Value {
    let status = SPREAD_STATUS.lock().unwrap().clone().unwrap_or_default();
    let peers: Vec<serde_json::Value> = {
        let mut peers: Vec<_> = registry()
            .lock()
            .unwrap()
            .by_node
            .values()
            .cloned()
            .collect();
        peers.sort_by(|left, right| left.node.cmp(&right.node));
        peers
            .iter()
            .map(|route| {
                serde_json::json!({
                    "node": route.node,
                    "peer_addr": route.peer_addr,
                    "peer_spki_sha256": route.spki_sha256,
                    "region": route.region,
                    "transport": transport_name(&route.node),
                })
            })
            .collect()
    };
    serde_json::json!({
        "region": region(),
        "peer_listener": published().map(|(addr, fingerprint)| serde_json::json!({
            "advertise": addr,
            "spki_sha256": fingerprint,
            "tls": tls_scope().name(),
        })),
        "durability_spread": {
            "setting": spread_setting().name(),
            "effective": if status.spread.is_empty() { "any" } else { status.spread },
            "ensemble": status.ensemble.iter().map(|(node, region)| serde_json::json!({
                "node": node,
                "region": region,
            })).collect::<Vec<_>>(),
            "waiting_for_outside_follower": status.waiting_for_outside_follower,
            "fleet_proofs": FLEET_PROOFS.load(Ordering::Relaxed),
        },
        "tls_peers": peers,
        "peer_tls": {
            "accepted_on_fleet_proof": STALE_ACCEPTS.load(Ordering::Relaxed),
            "fingerprint_refusals": PIN_REFUSALS.load(Ordering::Relaxed),
            "unauthenticated_refused": UNAUTHENTICATED.load(Ordering::Relaxed),
            "handshakes_failed": HANDSHAKES_FAILED.load(Ordering::Relaxed),
            "connections_shed": CONNECTIONS_SHED.load(Ordering::Relaxed),
        },
    })
}

// ── The fleet proof ─────────────────────────────────────────────────────────

const PROOF_DOMAIN: &str = "celld-peer-cert-v1";
const PROOF_SUFFIX: &str = ".peer.celld.invalid";
/// Hosts under this suffix exist only inside a dialing process: the name
/// selects the registry entry that holds the real address and the pin.
const DIAL_SUFFIX: &str = ".dial.celld.invalid";

/// The label of a dial host that names the target node: `i` and the node ID
/// in hex. The name travels as the TLS server name, so an ingress that shares
/// one public port between several nodes (and with other TLS traffic) can
/// route the connection without ending TLS. A node ID too long for one DNS
/// label gets `h` and a hash; such a node needs a port of its own.
pub fn node_label(node: &str) -> String {
    if node.len() <= 31 {
        format!("i{}", hex(node.as_bytes()))
    } else {
        format!("h{}", hex(&Sha256::digest(node.as_bytes())[..16]))
    }
}

static FLEET_KEY: OnceLock<[u8; 32]> = OnceLock::new();
static DIAL_TLS: AtomicBool = AtomicBool::new(false);
static STALE_ACCEPTS: AtomicU64 = AtomicU64::new(0);
static PIN_REFUSALS: AtomicU64 = AtomicU64::new(0);
/// Listener counters, kept here so `/state` reads one place.
pub static UNAUTHENTICATED: AtomicU64 = AtomicU64::new(0);
pub static HANDSHAKES_FAILED: AtomicU64 = AtomicU64::new(0);
pub static CONNECTIONS_SHED: AtomicU64 = AtomicU64::new(0);

/// Give the dialer the fleet secret it verifies certificates with.
pub fn install_fleet_key(key: &[u8; 32]) {
    let _ = FLEET_KEY.set(*key);
}

/// Dial peers that publish a peer listener over TLS. A node enables this
/// when it has a peer listener itself; an operator command always does.
/// Call it before the first peer client is built.
pub fn enable_tls_dialing() {
    DIAL_TLS.store(true, Ordering::SeqCst);
}

pub fn tls_dialing() -> bool {
    DIAL_TLS.load(Ordering::SeqCst)
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The DNS name a certificate of `node` with this key must carry.
fn proof_name(key: &[u8; 32], node: &str, spki_sha256: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
    mac.update(format!("{PROOF_DOMAIN}\n{node}\n{spki_sha256}").as_bytes());
    let proof = hex(&mac.finalize().into_bytes());
    // A DNS label holds 63 bytes, the proof 64.
    format!("{}.{}{PROOF_SUFFIX}", &proof[..32], &proof[32..])
}

// ── The server identity ─────────────────────────────────────────────────────

/// What this node publishes in its lease, and the listener configuration
/// that proves it.
pub struct PeerIdentity {
    /// `HOST:PORT` other nodes dial.
    pub advertise: String,
    /// Lowercase hex SHA-256 of the certificate's SubjectPublicKeyInfo.
    pub spki_sha256: String,
    server: Arc<rustls::ServerConfig>,
}

static IDENTITY: OnceLock<PeerIdentity> = OnceLock::new();

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A fresh key pair, its fleet-proof certificate, and the key's hash.
fn generate_certificate(
    key: &[u8; 32],
    node: &str,
) -> anyhow::Result<(
    rcgen::KeyPair,
    rustls::pki_types::CertificateDer<'static>,
    String,
)> {
    use rcgen::PublicKeyData as _;
    let key_pair = rcgen::KeyPair::generate().context("generate the peer listener key")?;
    let spki_sha256 = hex(&Sha256::digest(key_pair.subject_public_key_info()));
    let mut params = rcgen::CertificateParams::new(vec![proof_name(key, node, &spki_sha256)])
        .context("build the peer listener certificate")?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "celld peer");
    let der = params
        .self_signed(&key_pair)
        .context("sign the peer listener certificate")?
        .der()
        .clone();
    // The dialer hashes the key as webpki reads it back out of the
    // certificate. Prove here that both sides hash the same bytes.
    let (read_back, _) = read_certificate(&der)?;
    anyhow::ensure!(
        read_back == spki_sha256,
        "the peer listener certificate does not carry the generated key"
    );
    Ok((key_pair, der, spki_sha256))
}

fn generate_identity(key: &[u8; 32], node: &str, advertise: &str) -> anyhow::Result<PeerIdentity> {
    let (key_pair, der, spki_sha256) = generate_certificate(key, node)?;
    let private = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
    );
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("select TLS 1.3 for the peer listener")?
        .with_no_client_auth()
        .with_single_cert(vec![der], private)
        .context("install the peer listener certificate")?;
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    // No resumption and no early data: every connection proves the key
    // again, and nothing a stranger sends is acted on before the handshake
    // completes.
    server.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    server.send_tls13_tickets = 0;
    server.max_early_data_size = 0;
    Ok(PeerIdentity {
        advertise: advertise.to_string(),
        spki_sha256,
        server: Arc::new(server),
    })
}

/// Create this process's key pair and certificate. Called once, after the
/// fleet secret is read and before the first lease is published.
pub fn install_identity(
    key: &[u8; 32],
    node: &str,
    advertise: &str,
) -> anyhow::Result<&'static PeerIdentity> {
    install_fleet_key(key);
    let identity = generate_identity(key, node, advertise)?;
    IDENTITY
        .set(identity)
        .map_err(|_| anyhow!("the peer listener identity is already installed"))?;
    Ok(IDENTITY.get().expect("installed above"))
}

/// The peer transport this node publishes in its lease: the address and
/// the key fingerprint.
pub fn published() -> Option<(&'static str, &'static str)> {
    IDENTITY
        .get()
        .map(|identity| (identity.advertise.as_str(), identity.spki_sha256.as_str()))
}

pub fn acceptor() -> Option<tokio_rustls::TlsAcceptor> {
    IDENTITY
        .get()
        .map(|identity| tokio_rustls::TlsAcceptor::from(identity.server.clone()))
}

/// The SubjectPublicKeyInfo hash and the DNS names of a certificate.
fn read_certificate(
    der: &rustls::pki_types::CertificateDer<'_>,
) -> anyhow::Result<(String, Vec<String>)> {
    let certificate = webpki::EndEntityCert::try_from(der)
        .map_err(|error| anyhow!("parse the peer certificate: {error}"))?;
    let spki = certificate.subject_public_key_info();
    let names = certificate.valid_dns_names().map(str::to_string).collect();
    Ok((hex(&Sha256::digest(spki.as_ref())), names))
}

/// Parse `--peer-advertise`: `IP:PORT` or `HOST:PORT`. A public address is
/// the point of the peer listener, so none of the private-network rules of
/// `--advertise` apply.
pub fn parse_peer_advertise(value: &str) -> anyhow::Result<String> {
    let advertise = crate::startup::parse_advertise(value).map_err(|error| {
        anyhow!(
            "{}",
            error.to_string().replace("--advertise", "--peer-advertise")
        )
    })?;
    Ok(advertise.to_string())
}

// ── The dial registry ───────────────────────────────────────────────────────

/// One peer's TLS route, as its lease published it.
pub struct PeerRoute {
    pub node: String,
    host: String,
    pub port: u16,
    /// The published `peer_addr`, for messages.
    pub peer_addr: String,
    /// The published key fingerprint.
    pub spki_sha256: String,
    /// The node's region label, from the same lease.
    pub region: Option<String>,
    dial_host: String,
    /// The expiry of the newest lease that published this route.
    expires_ms: AtomicU64,
    /// The key the peer presented on the last handshake.
    seen: Mutex<Option<String>>,
    /// Monotonic ms of the last lease re-read this route asked for.
    refresh_asked_ms: AtomicU64,
}

impl PeerRoute {
    /// The key hash of the last certificate the peer presented to this
    /// process, accepted or not.
    pub fn presented(&self) -> Option<String> {
        self.seen.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Registry {
    by_node: HashMap<String, Arc<PeerRoute>>,
    by_dial_host: HashMap<String, Arc<PeerRoute>>,
    /// The newest lease expiry seen per node, so an older copy of a lease
    /// (the shared fleet sample lags the lease itself) never replaces a
    /// newer route.
    newest_ms: HashMap<String, u64>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

/// Superseded routes are kept so a connection in flight still resolves; past
/// this many the registry keeps only each node's current route.
const REGISTRY_CAP: usize = 4_096;

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(Default::default)
}

fn split_host_port(address: &str) -> Option<(String, u16)> {
    if let Ok(address) = address.parse::<SocketAddr>() {
        return Some((address.ip().to_string(), address.port()));
    }
    let (host, port) = address.rsplit_once(':')?;
    let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// Record what a lease says about a peer's TLS route. Every lease read
/// passes through here, so the registry is as fresh as the newest lease the
/// process has seen. A lease without a peer listener clears the route.
pub fn observe_lease(
    node: &str,
    expires_ms: u64,
    region: Option<&str>,
    peer_addr: Option<&str>,
    spki_sha256: Option<&str>,
) {
    let route = match (peer_addr, spki_sha256) {
        (Some(peer_addr), Some(pin)) if is_sha256_hex(pin) => {
            split_host_port(peer_addr).map(|(host, port)| (peer_addr, pin, host, port))
        }
        _ => None,
    };
    let mut registry = registry().lock().unwrap();
    if registry
        .newest_ms
        .get(node)
        .is_some_and(|newest| expires_ms < *newest)
    {
        return;
    }
    if registry.newest_ms.len() >= REGISTRY_CAP && !registry.newest_ms.contains_key(node) {
        let known: Vec<String> = registry.by_node.keys().cloned().collect();
        registry.newest_ms.retain(|node, _| known.contains(node));
    }
    registry.newest_ms.insert(node.to_string(), expires_ms);
    let Some((peer_addr, pin, host, port)) = route else {
        registry.by_node.remove(node);
        return;
    };
    if let Some(known) = registry.by_node.get(node) {
        if known.peer_addr == peer_addr
            && known.spki_sha256 == pin
            && known.region.as_deref() == region
        {
            known.expires_ms.store(expires_ms, Ordering::Relaxed);
            return;
        }
    }
    // The name changes with the pin, so a connection pool keyed by host
    // never reuses a connection across a certificate change.
    let digest = Sha256::digest(format!("{node}\n{peer_addr}\n{pin}").as_bytes());
    let dial_host = format!(
        "n{}.{}{DIAL_SUFFIX}",
        hex(&digest[..16]),
        node_label(node)
    );
    let route = Arc::new(PeerRoute {
        node: node.to_string(),
        host,
        port,
        peer_addr: peer_addr.to_string(),
        spki_sha256: pin.to_string(),
        region: region.map(str::to_string),
        dial_host: dial_host.clone(),
        expires_ms: AtomicU64::new(expires_ms),
        seen: Mutex::new(None),
        refresh_asked_ms: AtomicU64::new(0),
    });
    if registry.by_dial_host.len() >= REGISTRY_CAP {
        let current: Vec<Arc<PeerRoute>> = registry.by_node.values().cloned().collect();
        registry.by_dial_host = current
            .into_iter()
            .map(|route| (route.dial_host.clone(), route))
            .collect();
    }
    registry.by_dial_host.insert(dial_host, route.clone());
    registry.by_node.insert(node.to_string(), route);
}

/// The TLS route of `node`, when this process dials TLS and the node's
/// lease publishes a peer listener.
pub fn route(node: &str) -> Option<Arc<PeerRoute>> {
    if !tls_dialing() {
        return None;
    }
    let route = registry().lock().unwrap().by_node.get(node).cloned()?;
    if tls_scope() == TlsScope::CrossRegion
        && celld_logic::region::same(region(), route.region.as_deref())
    {
        // The same region is the same private network, by the operator's
        // word: the internal address, as before the peer listener existed.
        return None;
    }
    Some(route)
}

/// Whether the newest lease of `node` this process has read publishes a
/// peer listener, whatever this process dials.
pub fn publishes_listener(node: &str) -> bool {
    registry().lock().unwrap().by_node.contains_key(node)
}

/// What a node says once at startup about each live peer it will reach
/// without TLS although one of the two has a peer listener. `None` when
/// both or neither have one.
pub fn mixed_transport_note(
    own_region: Option<&str>,
    peer: &str,
    peer_addr: &str,
    peer_region: Option<&str>,
) -> Option<String> {
    let own = published().is_some();
    let theirs = publishes_listener(peer);
    if own == theirs {
        return None;
    }
    if tls_scope() == TlsScope::CrossRegion && celld_logic::region::same(own_region, peer_region) {
        // Plain inside the region is what this node was told to do.
        return None;
    }
    let place = if celld_logic::region::outside(own_region, peer_region) {
        format!(
            ", and it is in another region ({}). A plain address rarely routes between \
             datacenters: give every node a peer listener before the fleet spans two",
            peer_region.unwrap_or("none")
        )
    } else {
        String::new()
    };
    Some(if own {
        format!(
            "node {peer} has no peer listener, so this node reaches it without TLS at its \
             internal address {peer_addr}{place}"
        )
    } else {
        format!(
            "node {peer} has a peer listener and this node has none, so this node reaches it \
             without TLS at its internal address {peer_addr}{place}"
        )
    })
}

/// `scheme://authority` for a request to `node`, whose lease names the plain
/// internal address `addr`.
pub fn origin(node: &str, addr: &str) -> String {
    match route(node) {
        Some(route) => format!("https://{}:{}", route.dial_host, route.port),
        None => format!("http://{addr}"),
    }
}

/// The URL of `path` on `node`.
pub fn url(node: &str, addr: &str, path: &str) -> String {
    format!("{}{path}", origin(node, addr))
}

/// `tls` or `plain`: how this process reaches `node`.
pub fn transport_name(node: &str) -> &'static str {
    if route(node).is_some() {
        "tls"
    } else {
        "plain"
    }
}

// ── Reading a lease again ───────────────────────────────────────────────────

type Refresher = Box<dyn Fn(String) + Send + Sync>;
static REFRESHER: OnceLock<Refresher> = OnceLock::new();
const REFRESH_INTERVAL_MS: u64 = 500;

/// Install the function that reads one node's lease again. It runs on the
/// handshake path, so it must only start the read, not wait for it. The
/// read ends in [`observe_lease`].
pub fn install_lease_refresher(refresher: impl Fn(String) + Send + Sync + 'static) {
    let _ = REFRESHER.set(Box::new(refresher));
}

fn ask_refresh(route: &PeerRoute) {
    let Some(refresher) = REFRESHER.get() else {
        return;
    };
    let now = crate::asyncrt::mono_ms().max(1);
    let last = route.refresh_asked_ms.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < REFRESH_INTERVAL_MS {
        return;
    }
    if route
        .refresh_asked_ms
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        refresher(route.node.clone());
    }
}

// ── The dialer ──────────────────────────────────────────────────────────────

#[derive(Debug)]
struct FleetVerifier {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

fn refuse(reason: impl std::fmt::Display) -> rustls::Error {
    rustls::Error::General(format!("celld peer certificate refused: {reason}"))
}

impl rustls::client::danger::ServerCertVerifier for FleetVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // No certificate authority, no system roots and no host name trust:
        // the name only selects the route this process built from a lease.
        let rustls::pki_types::ServerName::DnsName(name) = server_name else {
            return Err(refuse("not a fleet peer route"));
        };
        let route = registry()
            .lock()
            .unwrap()
            .by_dial_host
            .get(name.as_ref())
            .cloned()
            .ok_or_else(|| refuse("not a fleet peer route"))?;
        let key = FLEET_KEY
            .get()
            .ok_or_else(|| refuse("this process has not read the fleet secret"))?;
        let (presented, names) =
            read_certificate(end_entity).map_err(|_| refuse("the certificate does not parse"))?;
        *route.seen.lock().unwrap() = Some(presented.clone());
        let expected = proof_name(key, &route.node, &presented);
        let proven = names.iter().fold(false, |proven, name| {
            use subtle::ConstantTimeEq as _;
            proven | bool::from(name.as_bytes().ct_eq(expected.as_bytes()))
        });
        if !proven {
            return Err(refuse(format_args!(
                "it carries no fleet proof for node {}: the listener at {} belongs to another \
                 fleet or another node",
                route.node, route.peer_addr
            )));
        }
        if presented == route.spki_sha256 {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        let lease_expires_ms = route.expires_ms.load(Ordering::Relaxed);
        if now.as_secs().saturating_mul(1_000) < lease_expires_ms {
            // A live lease names the one process that may answer as this
            // node. Another key under the same node id is a process that
            // exited and still listens, or a restart this process has not
            // read yet. Read the lease again; the caller's retry decides.
            PIN_REFUSALS.fetch_add(1, Ordering::Relaxed);
            ask_refresh(&route);
            tracing::warn!(
                event = "peer_tls_fingerprint_mismatch",
                node = %route.node,
                peer_addr = %route.peer_addr,
                lease_spki_sha256 = %route.spki_sha256,
                presented_spki_sha256 = %presented,
                "peer presented a key its live lease does not publish; refused, reading the lease again"
            );
            return Err(refuse(format_args!(
                "the key {presented} does not match the fingerprint {} in the live lease of \
                 node {}",
                route.spki_sha256, route.node
            )));
        }
        // The lease expired, so it describes no running process: this is a
        // node that restarted and serves its follower fragments before it
        // installs its next lease. The fleet proof and the handshake
        // signature still bind the key to the node id.
        STALE_ACCEPTS.fetch_add(1, Ordering::Relaxed);
        ask_refresh(&route);
        tracing::info!(
            event = "peer_tls_accepted_on_fleet_proof",
            node = %route.node,
            peer_addr = %route.peer_addr,
            lease_spki_sha256 = %route.spki_sha256,
            presented_spki_sha256 = %presented,
            "peer presented a new key after its lease expired; accepted on its fleet proof"
        );
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(refuse("the peer transport is TLS 1.3 only"))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn client_config() -> rustls::ClientConfig {
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the ring provider supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(FleetVerifier { algorithms }))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    // A resumed session skips the certificate. Every connection verifies.
    config.resumption = rustls::client::Resumption::disabled();
    config
}

struct MeshResolver;

impl reqwest::dns::Resolve for MeshResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let name = name.as_str().to_string();
            let host = if name.ends_with(DIAL_SUFFIX) {
                let route = registry()
                    .lock()
                    .unwrap()
                    .by_dial_host
                    .get(&name)
                    .cloned()
                    .ok_or_else(|| anyhow!("no fleet peer route named {name}"))?;
                route.host.clone()
            } else {
                name
            };
            // The connector replaces the port with the URL's.
            let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
                Ok(ip) => vec![SocketAddr::new(ip, 0)],
                Err(_) => tokio::net::lookup_host((host.as_str(), 0)).await?.collect(),
            };
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The builder every peer HTTP client starts from. Without TLS dialing it
/// is the plain builder, so a node without a peer listener keeps the
/// client it always had.
pub fn peer_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if !tls_dialing() {
        return builder;
    }
    builder
        .use_preconfigured_tls(client_config())
        .dns_resolver(Arc::new(MeshResolver))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier as _;

    const HOUR_MS: u64 = 3_600_000;

    fn now_ms() -> u64 {
        rustls::pki_types::UnixTime::now().as_secs() * 1_000
    }

    fn verify(
        dial_host: &str,
        der: &rustls::pki_types::CertificateDer<'_>,
    ) -> Result<(), rustls::Error> {
        let provider = provider();
        let verifier = FleetVerifier {
            algorithms: provider.signature_verification_algorithms,
        };
        let name = rustls::pki_types::ServerName::try_from(dial_host.to_string()).unwrap();
        verifier
            .verify_server_cert(der, &[], &name, &[], rustls::pki_types::UnixTime::now())
            .map(|_| ())
    }

    fn dial_host(node: &str) -> String {
        registry()
            .lock()
            .unwrap()
            .by_node
            .get(node)
            .unwrap()
            .dial_host
            .clone()
    }

    #[test]
    fn the_dial_host_names_the_node_in_one_dns_label() {
        assert_eq!(node_label("node-a"), "i6e6f64652d61");
        assert_eq!(node_label(&"n".repeat(31)).len(), 63);
        let long = node_label(&"n".repeat(32));
        assert!(long.starts_with('h') && long.len() == 33);
    }

    #[test]
    fn a_certificate_needs_the_fleet_proof_and_the_live_lease_fingerprint() {
        let key = [7_u8; 32];
        install_fleet_key(&key);
        let (_, der, presented) = generate_certificate(&key, "node-a").unwrap();
        assert!(is_sha256_hex(&presented));
        assert!(generate_identity(&key, "node-a", "127.0.0.1:1").is_ok());
        let live = now_ms() + HOUR_MS;

        // The published key and the proof: accepted.
        observe_lease(
            "node-a",
            live,
            None,
            Some("127.0.0.1:9443"),
            Some(&presented),
        );
        verify(&dial_host("node-a"), &der).unwrap();

        // A live lease that publishes another key: refused, although the
        // certificate carries a valid fleet proof for this node.
        let refused = PIN_REFUSALS.load(Ordering::Relaxed);
        observe_lease(
            "node-a",
            live + 1,
            None,
            Some("127.0.0.1:9443"),
            Some(&"0".repeat(64)),
        );
        let error = verify(&dial_host("node-a"), &der).unwrap_err();
        assert!(
            error.to_string().contains("does not match the fingerprint"),
            "{error}"
        );
        assert_eq!(PIN_REFUSALS.load(Ordering::Relaxed), refused + 1);
        assert_eq!(
            route_for_test("node-a").presented().as_deref(),
            Some(presented.as_str())
        );

        // The same certificate does not prove another node id, even when
        // that node's lease publishes exactly this key.
        observe_lease(
            "node-b",
            live,
            None,
            Some("127.0.0.1:9444"),
            Some(&presented),
        );
        assert!(verify(&dial_host("node-b"), &der).is_err());

        // A certificate made without the fleet secret is refused even
        // though the lease publishes its key.
        let (_, foreign, foreign_key) = generate_certificate(&[9_u8; 32], "node-c").unwrap();
        observe_lease(
            "node-c",
            live,
            None,
            Some("127.0.0.1:9445"),
            Some(&foreign_key),
        );
        let error = verify(&dial_host("node-c"), &foreign).unwrap_err();
        assert!(error.to_string().contains("no fleet proof"), "{error}");

        // A name that is no registered route is refused.
        assert!(verify("example.com", &der).is_err());
    }

    fn route_for_test(node: &str) -> Arc<PeerRoute> {
        registry()
            .lock()
            .unwrap()
            .by_node
            .get(node)
            .cloned()
            .unwrap()
    }

    #[test]
    fn an_expired_lease_is_no_fingerprint() {
        let key = [7_u8; 32];
        install_fleet_key(&key);
        let (_, der, _) = generate_certificate(&key, "node-r").unwrap();
        // The lease of the process that exited: expired, another key.
        let expired = now_ms().saturating_sub(5_000);
        observe_lease(
            "node-r",
            expired,
            None,
            Some("127.0.0.1:9450"),
            Some(&"1".repeat(64)),
        );
        let accepted = STALE_ACCEPTS.load(Ordering::Relaxed);
        verify(&dial_host("node-r"), &der).unwrap();
        assert!(STALE_ACCEPTS.load(Ordering::Relaxed) > accepted);
        // Still only with the fleet proof.
        let (_, foreign, _) = generate_certificate(&[9_u8; 32], "node-r").unwrap();
        assert!(verify(&dial_host("node-r"), &foreign).is_err());
    }

    #[test]
    fn an_older_copy_of_a_lease_never_replaces_a_newer_route() {
        let new_pin = "a".repeat(64);
        let old_pin = "b".repeat(64);
        observe_lease(
            "node-o",
            2_000,
            None,
            Some("peer.example:8443"),
            Some(&new_pin),
        );
        // The fleet sample still carries the lease of the previous process.
        observe_lease(
            "node-o",
            1_000,
            None,
            Some("peer.example:8443"),
            Some(&old_pin),
        );
        assert_eq!(route_for_test("node-o").spki_sha256, new_pin);
        observe_lease("node-o", 1_500, None, None, None);
        assert_eq!(route_for_test("node-o").spki_sha256, new_pin);
        // A renewal keeps the route and moves its expiry.
        let before = dial_host("node-o");
        observe_lease(
            "node-o",
            3_000,
            None,
            Some("peer.example:8443"),
            Some(&new_pin),
        );
        assert_eq!(dial_host("node-o"), before);
        assert_eq!(
            route_for_test("node-o").expires_ms.load(Ordering::Relaxed),
            3_000
        );
    }

    #[test]
    fn a_lease_without_a_peer_listener_clears_the_route() {
        enable_tls_dialing();
        observe_lease(
            "node-x",
            1,
            None,
            Some("peer.example:8443"),
            Some(&"a".repeat(64)),
        );
        assert!(url("node-x", "10.0.0.1:8081", "/peer/probe").starts_with("https://n"));
        assert!(url("node-x", "10.0.0.1:8081", "/peer/probe").ends_with(":8443/peer/probe"));
        observe_lease("node-x", 2, None, None, None);
        assert_eq!(
            url("node-x", "10.0.0.1:8081", "/peer/probe"),
            "http://10.0.0.1:8081/peer/probe"
        );
        // A malformed fingerprint is no route.
        observe_lease("node-x", 3, None, Some("peer.example:8443"), Some("ABC"));
        assert_eq!(transport_name("node-x"), "plain");
    }

    #[test]
    fn cross_region_scope_keeps_the_internal_address_inside_the_region() {
        // The one test that installs the node settings: every other test
        // uses peers without a label, which this scope never touches.
        install_node(
            Some("lon".to_string()),
            SpreadSetting::Auto,
            TlsScope::CrossRegion,
        )
        .unwrap();
        enable_tls_dialing();
        let pin = "c".repeat(64);
        observe_lease("near", 1, Some("lon"), Some("203.0.113.1:8443"), Some(&pin));
        observe_lease("far", 1, Some("waw"), Some("203.0.113.2:8443"), Some(&pin));
        observe_lease("unlabeled", 1, None, Some("203.0.113.3:8443"), Some(&pin));
        assert_eq!(
            url("near", "node-near:8081", "/peer/probe"),
            "http://node-near:8081/peer/probe"
        );
        assert_eq!(transport_name("far"), "tls");
        assert_eq!(transport_name("unlabeled"), "tls");
        // The lease still publishes the listener, whatever this node dials.
        assert!(publishes_listener("near"));
        // A label that changes moves the node to the other transport.
        observe_lease("near", 2, Some("waw"), Some("203.0.113.1:8443"), Some(&pin));
        assert_eq!(transport_name("near"), "tls");
    }

    #[test]
    fn peer_advertise_accepts_public_addresses() {
        assert_eq!(
            parse_peer_advertise("203.0.113.7:8443").unwrap(),
            "203.0.113.7:8443"
        );
        assert_eq!(
            parse_peer_advertise("node-a.example.com:8443").unwrap(),
            "node-a.example.com:8443"
        );
        assert!(parse_peer_advertise("0.0.0.0:8443").is_err());
        assert!(parse_peer_advertise("203.0.113.7").is_err());
    }
}
