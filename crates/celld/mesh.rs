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
//! publishes one over TLS. The trust chain has no certificate authority:
//!
//! - Each process creates a key pair and a self-signed certificate at
//!   startup. The key never leaves memory.
//! - The certificate carries a **fleet proof**: an HMAC under the fleet
//!   secret (`fleet/peer-auth.json`) over the node id and the SHA-256 of the
//!   certificate's SubjectPublicKeyInfo. A dialer recomputes it for the node
//!   it means to reach and refuses a certificate without it, so only a
//!   process that read the fleet secret from the bucket can answer as that
//!   node, and the TLS handshake proves it holds the key.
//! - The node publishes the SubjectPublicKeyInfo hash (`peer_cert_sha256`)
//!   and its peer address (`peer_addr`) in its lease. A dialer compares the
//!   presented key with that pin. A mismatch with a valid fleet proof is a
//!   restarted process whose lease the dialer has not read again yet: the
//!   connection is accepted and reported, never trusted on the pin alone.
//!
//! The pin cannot be the only check. A restarting node serves seal and tail
//! requests for its follower fragments before it installs its lease, so that
//! a fleet that restarts together can recover acknowledged writes
//! (guarantees.md, "The takeover recovery gate"). In that window the lease
//! still holds the predecessor's pin, and a pin-only dialer would read every
//! restarted follower as gone.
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
}

static NODE: OnceLock<NodeMesh> = OnceLock::new();

/// Record this process's region label and spread setting. Called once at
/// node startup, before the first lease is published.
pub fn install_node(region: Option<String>, spread: SpreadSetting) -> anyhow::Result<()> {
    if let Some(region) = &region {
        validate_region(region)?;
    }
    anyhow::ensure!(
        !(spread == SpreadSetting::Region && region.is_none()),
        "CELLD_DURABILITY_SPREAD=region needs a region label: set --node-region or CELLD_REGION"
    );
    NODE.set(NodeMesh {
        // One label for the life of the process; the core's configuration
        // is `Copy` and borrows it.
        region: region.map(|region| &*Box::leak(region.into_boxed_str())),
        spread,
    })
    .map_err(|_| anyhow!("the node mesh settings are already installed"))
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

// ── The fleet proof ─────────────────────────────────────────────────────────

const PROOF_DOMAIN: &str = "celld-peer-cert-v1";
const PROOF_SUFFIX: &str = ".peer.celld.invalid";
/// Hosts under this suffix exist only inside a dialing process: the name
/// selects the registry entry that holds the real address and the pin.
const DIAL_SUFFIX: &str = ".dial.celld.invalid";

static FLEET_KEY: OnceLock<[u8; 32]> = OnceLock::new();
static DIAL_TLS: AtomicBool = AtomicBool::new(false);
static STALE_PINS: AtomicU64 = AtomicU64::new(0);

/// Give the dialer the fleet secret it verifies certificates with.
pub fn install_fleet_key(key: &[u8; 32]) {
    let _ = FLEET_KEY.set(*key);
}

/// Dial peers that publish a peer listener over TLS. A node enables this
/// when it has a peer listener itself; an operator command always does.
pub fn enable_tls_dialing() {
    DIAL_TLS.store(true, Ordering::SeqCst);
}

pub fn tls_dialing() -> bool {
    DIAL_TLS.load(Ordering::SeqCst)
}

/// Connections accepted on a fleet proof while the lease pin named another
/// key. Reported in `/state`.
pub fn stale_pins() -> u64 {
    STALE_PINS.load(Ordering::Relaxed)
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
    pub cert_sha256: String,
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
    let cert_sha256 = hex(&Sha256::digest(key_pair.subject_public_key_info()));
    let mut params = rcgen::CertificateParams::new(vec![proof_name(key, node, &cert_sha256)])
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
        read_back == cert_sha256,
        "the peer listener certificate does not carry the generated key"
    );
    Ok((key_pair, der, cert_sha256))
}

fn generate_identity(key: &[u8; 32], node: &str, advertise: &str) -> anyhow::Result<PeerIdentity> {
    let (key_pair, der, cert_sha256) = generate_certificate(key, node)?;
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
    Ok(PeerIdentity {
        advertise: advertise.to_string(),
        cert_sha256,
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

/// The peer transport this node publishes in its lease.
pub fn published() -> Option<(&'static str, &'static str)> {
    IDENTITY
        .get()
        .map(|identity| (identity.advertise.as_str(), identity.cert_sha256.as_str()))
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

// ── The dial registry ───────────────────────────────────────────────────────

/// One peer's TLS route, as its lease published it.
pub struct PeerRoute {
    pub node: String,
    host: String,
    pub port: u16,
    /// The published `peer_addr`, for messages.
    pub peer_addr: String,
    /// The published pin.
    pub cert_sha256: String,
    dial_host: String,
    /// The key the peer presented on the last handshake.
    seen: Mutex<Option<String>>,
}

impl PeerRoute {
    /// The key hash of the last certificate this process accepted from the
    /// peer, if it has connected.
    pub fn presented(&self) -> Option<String> {
        self.seen.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Registry {
    by_node: HashMap<String, Arc<PeerRoute>>,
    by_dial_host: HashMap<String, Arc<PeerRoute>>,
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
/// passes through here, so the registry is as fresh as the leases the
/// process has seen. A lease without a peer listener clears the route.
pub fn observe_lease(node: &str, peer_addr: Option<&str>, cert_sha256: Option<&str>) {
    let route = match (peer_addr, cert_sha256) {
        (Some(peer_addr), Some(pin)) if is_sha256_hex(pin) => {
            split_host_port(peer_addr).map(|(host, port)| (peer_addr, pin, host, port))
        }
        _ => None,
    };
    let mut registry = registry().lock().unwrap();
    let Some((peer_addr, pin, host, port)) = route else {
        registry.by_node.remove(node);
        return;
    };
    if registry
        .by_node
        .get(node)
        .is_some_and(|known| known.peer_addr == peer_addr && known.cert_sha256 == pin)
    {
        return;
    }
    // The name changes with the pin, so a connection pool keyed by host
    // never reuses a connection across a certificate change.
    let digest = Sha256::digest(format!("{node}\n{peer_addr}\n{pin}").as_bytes());
    let dial_host = format!("n{}{DIAL_SUFFIX}", hex(&digest[..16]));
    let route = Arc::new(PeerRoute {
        node: node.to_string(),
        host,
        port,
        peer_addr: peer_addr.to_string(),
        cert_sha256: pin.to_string(),
        dial_host: dial_host.clone(),
        seen: Mutex::new(None),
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
    registry().lock().unwrap().by_node.get(node).cloned()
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

// ── The dialer ──────────────────────────────────────────────────────────────

#[derive(Debug)]
struct FleetVerifier {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

fn refuse(reason: &str) -> rustls::Error {
    rustls::Error::General(format!("celld peer certificate refused: {reason}"))
}

impl rustls::client::danger::ServerCertVerifier for FleetVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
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
        let expected = proof_name(key, &route.node, &presented);
        let proven = names.iter().fold(false, |proven, name| {
            use subtle::ConstantTimeEq as _;
            proven | bool::from(name.as_bytes().ct_eq(expected.as_bytes()))
        });
        if !proven {
            return Err(refuse(
                "it carries no fleet proof for the node this route names",
            ));
        }
        if presented != route.cert_sha256 {
            // The process restarted and its lease is not republished, or
            // this process holds an older lease. The fleet proof and the
            // handshake signature still bind the key to the node id.
            STALE_PINS.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                event = "peer_tls_pin_stale",
                node = %route.node,
                peer_addr = %route.peer_addr,
                lease_cert_sha256 = %route.cert_sha256,
                presented_cert_sha256 = %presented,
                "peer presented a newer certificate than its lease pins; accepted on its fleet proof"
            );
        }
        *route.seen.lock().unwrap() = Some(presented);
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
    rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the ring provider supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(FleetVerifier { algorithms }))
        .with_no_client_auth()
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

// ── Mixed fleets ────────────────────────────────────────────────────────────

/// A lease, reduced to what the transport check reads.
pub struct LeaseTransport<'a> {
    pub node: &'a str,
    pub addr: &'a str,
    pub peer_addr: Option<&'a str>,
}

impl LeaseTransport<'_> {
    /// Reachable only through its peer listener: it publishes that address
    /// as its internal one, because it has no other address a peer can use.
    fn mesh_only(&self) -> bool {
        self.peer_addr.is_some_and(|peer_addr| peer_addr == self.addr)
    }
}

/// Why this node cannot join the live fleet with its transport settings.
///
/// Two combinations cannot route and are refused before the node takes a
/// lease: a node without a peer listener beside a peer that is reachable
/// only through one, and a node reachable only through its peer listener
/// beside a peer that cannot dial TLS. Every other mix routes: TLS between
/// nodes that both have a peer listener, plain HTTP on the internal
/// addresses otherwise.
pub fn transport_conflict(
    own: &LeaseTransport<'_>,
    live: &[LeaseTransport<'_>],
) -> Option<String> {
    for peer in live.iter().filter(|peer| peer.node != own.node) {
        if own.peer_addr.is_none() && peer.mesh_only() {
            return Some(format!(
                "node {} is reachable only through its peer listener ({}), and this node has \
                 none. Start this node with --peer-listen and --peer-advertise",
                peer.node, peer.addr
            ));
        }
        if own.mesh_only() && peer.peer_addr.is_none() {
            return Some(format!(
                "node {} has no peer listener, and this node is reachable only through its \
                 own. Give this node an internal --advertise address that node {} can reach, \
                 or start node {} with --peer-listen first",
                peer.node, peer.node, peer.node
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier as _;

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
    fn a_certificate_needs_the_fleet_proof_for_the_dialed_node() {
        let key = [7_u8; 32];
        install_fleet_key(&key);
        let (_, der, presented) = generate_certificate(&key, "node-a").unwrap();
        assert!(is_sha256_hex(&presented));
        assert!(generate_identity(&key, "node-a", "127.0.0.1:1").is_ok());

        // The pinned key and the proof: accepted, and nothing is stale.
        observe_lease("node-a", Some("127.0.0.1:9443"), Some(&presented));
        let before = stale_pins();
        verify(&dial_host("node-a"), &der).unwrap();
        assert_eq!(stale_pins(), before);

        // A stale pin with a valid proof: accepted and counted.
        observe_lease("node-a", Some("127.0.0.1:9443"), Some(&"0".repeat(64)));
        verify(&dial_host("node-a"), &der).unwrap();
        assert_eq!(stale_pins(), before + 1);

        // The same certificate does not prove another node id, even when
        // that node's lease pins exactly this key.
        observe_lease("node-b", Some("127.0.0.1:9444"), Some(&presented));
        assert!(verify(&dial_host("node-b"), &der).is_err());

        // A certificate made without the fleet secret is refused even
        // though the lease pins its key.
        let (_, foreign, foreign_key) = generate_certificate(&[9_u8; 32], "node-c").unwrap();
        observe_lease("node-c", Some("127.0.0.1:9445"), Some(&foreign_key));
        assert!(verify(&dial_host("node-c"), &foreign).is_err());

        // A name that is no registered route is refused.
        assert!(verify("example.com", &der).is_err());
    }

    #[test]
    fn a_lease_without_a_peer_listener_clears_the_route() {
        enable_tls_dialing();
        observe_lease("node-x", Some("peer.example:8443"), Some(&"a".repeat(64)));
        assert!(url("node-x", "10.0.0.1:8081", "/peer/probe").starts_with("https://n"));
        assert!(url("node-x", "10.0.0.1:8081", "/peer/probe").ends_with(":8443/peer/probe"));
        observe_lease("node-x", None, None);
        assert_eq!(
            url("node-x", "10.0.0.1:8081", "/peer/probe"),
            "http://10.0.0.1:8081/peer/probe"
        );
        // A malformed pin is no route.
        observe_lease("node-x", Some("peer.example:8443"), Some("ABC"));
        assert_eq!(transport_name("node-x"), "plain");
    }

    #[test]
    fn mixed_fleets_that_cannot_route_are_named() {
        let plain = LeaseTransport { node: "p", addr: "10.0.0.1:8081", peer_addr: None };
        let dual = LeaseTransport {
            node: "d",
            addr: "10.0.0.2:8081",
            peer_addr: Some("203.0.113.2:8443"),
        };
        let mesh = LeaseTransport {
            node: "m",
            addr: "203.0.113.3:8443",
            peer_addr: Some("203.0.113.3:8443"),
        };
        assert!(transport_conflict(&plain, &[dual.clone_ref()]).is_none());
        assert!(transport_conflict(&dual, &[plain.clone_ref(), mesh.clone_ref()]).is_none());
        assert!(transport_conflict(&plain, &[mesh.clone_ref()]).is_some());
        assert!(transport_conflict(&mesh, &[plain.clone_ref()]).is_some());
        assert!(transport_conflict(&mesh, &[dual.clone_ref(), mesh.clone_ref()]).is_none());
    }

    impl<'a> LeaseTransport<'a> {
        fn clone_ref(&self) -> LeaseTransport<'a> {
            LeaseTransport { node: self.node, addr: self.addr, peer_addr: self.peer_addr }
        }
    }
}
