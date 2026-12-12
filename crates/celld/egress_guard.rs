// Fork addition (tlthiem/celld). Apache-2.0 license.

// The guard runs beside the outbound fetch, socket and WebSocket clients, in
// the adapters, not inside the execution boundary; its cache ages by the
// real clock.
#![allow(clippy::disallowed_methods)]

//! Fork: a Worker's outbound connections never reach the fleet's own
//! internal or peer listeners.
//!
//! A Worker that fetches a URL its client chose (a webhook target, an image
//! proxy) could otherwise reach `http://127.0.0.1:8081/shutdown` on its own
//! node, or another node's internal listener by its fleet address. The
//! operator token (`operator_auth`) refuses such a request at the listener;
//! this refuses it before it leaves, also where no token is set.
//!
//! A destination is refused when its address and port are
//!
//! - an address of this machine (loopback, unspecified, an interface
//!   address) on the port of this node's internal or peer listener, or
//! - the address a node of the fleet advertises for its internal or peer
//!   listener, by the name in its lease or by what that name resolves to.
//!
//! Everything else stays reachable: the node's public port, a sidecar on
//! loopback (the firecell runtime API on `127.0.0.1:7070`), any other host.
//!
//! An IP literal is checked before the connection. A name is checked on
//! what it resolves to at the moment the client resolves it (the
//! [`GuardedResolver`] of the fetch clients, [`connect_tcp`] for sockets and
//! WebSockets), so a name that answers once with a public address and then
//! with `127.0.0.1` gains nothing. The resolver learns the port the request
//! is for from [`note_destination`]; without that note it refuses a guarded
//! address on every port.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long what a fleet address resolved to, or this machine's interface
/// addresses, stay cached.
const CACHE_FOR: Duration = Duration::from_secs(30);
/// How long a noted destination port is kept for the resolver.
const NOTE_FOR: Duration = Duration::from_secs(60);
const MAX_NOTED_HOSTS: usize = 4096;
const MAX_FLEET_NODES: usize = 1024;
/// A lease that expired longer ago than this no longer names a node.
const FLEET_FORGET_MS: u64 = 10 * 60 * 1000;

/// A refused destination, as the error of a resolver or a redirect hop, so
/// the fetch op can show the Worker the reason instead of reqwest's outer
/// message.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Destinations refused since the process started.
pub static REFUSED: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct State {
    /// This node's internal and peer listener ports.
    local_ports: BTreeSet<u16>,
    /// The internal and peer listener addresses each node advertises, with
    /// its lease's expiry.
    fleet: HashMap<String, (u64, Vec<(String, u16)>)>,
    resolved: HashMap<String, (Instant, Vec<IpAddr>)>,
    interfaces: Option<(Instant, Vec<IpAddr>)>,
    noted: HashMap<String, Vec<(u16, Instant)>>,
}

fn state() -> &'static Mutex<State> {
    static STATE: std::sync::OnceLock<Mutex<State>> = std::sync::OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn split_host_port(address: &str) -> Option<(String, u16)> {
    if let Ok(address) = address.parse::<SocketAddr>() {
        return Some((address.ip().to_string(), address.port()));
    }
    let (host, port) = address.rsplit_once(':')?;
    let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_ascii_lowercase(), port))
}

fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

/// Guard a listener of this node: its port on every address of this
/// machine.
pub fn protect_listener(address: SocketAddr) {
    state().lock().unwrap().local_ports.insert(address.port());
}

/// Record the internal and peer listener addresses a lease advertises.
/// Every decoded lease passes through here, this node's own included.
pub fn observe_node(node: &str, expires_ms: u64, addr: &str, peer_addr: Option<&str>) {
    let addresses: Vec<(String, u16)> = [Some(addr), peer_addr]
        .into_iter()
        .flatten()
        .filter_map(split_host_port)
        .collect();
    let mut state = state().lock().unwrap();
    if let Some((known, _)) = state.fleet.get(node) {
        if *known > expires_ms {
            return;
        }
    }
    if state.fleet.len() >= MAX_FLEET_NODES && !state.fleet.contains_key(node) {
        let newest = state
            .fleet
            .values()
            .map(|(expires, _)| *expires)
            .max()
            .unwrap_or(0);
        state
            .fleet
            .retain(|_, (expires, _)| expires.saturating_add(FLEET_FORGET_MS) >= newest);
        if state.fleet.len() >= MAX_FLEET_NODES {
            return;
        }
    }
    state
        .fleet
        .insert(node.to_string(), (expires_ms, addresses));
}

/// Tell the resolver which port a request to `host` is for, before the
/// client resolves it.
pub fn note_destination(host: &str, port: u16) {
    let host = host.to_ascii_lowercase();
    let now = Instant::now();
    let mut state = state().lock().unwrap();
    if state.noted.len() >= MAX_NOTED_HOSTS && !state.noted.contains_key(&host) {
        state.noted.retain(|_, ports| {
            ports.retain(|(_, at)| now.duration_since(*at) < NOTE_FOR);
            !ports.is_empty()
        });
        if state.noted.len() >= MAX_NOTED_HOSTS {
            // A flood of names: forget them all. The resolver then guards
            // every port of those names, which refuses more, never less.
            state.noted.clear();
        }
    }
    let ports = state.noted.entry(host).or_default();
    ports.retain(|(noted, at)| *noted != port && now.duration_since(*at) < NOTE_FOR);
    ports.push((port, now));
}

fn noted_ports(host: &str) -> Option<Vec<u16>> {
    let now = Instant::now();
    let state = state().lock().unwrap();
    let ports: Vec<u16> = state
        .noted
        .get(&host.to_ascii_lowercase())?
        .iter()
        .filter(|(_, at)| now.duration_since(*at) < NOTE_FOR)
        .map(|(port, _)| *port)
        .collect();
    (!ports.is_empty()).then_some(ports)
}

/// Every port the guard protects anywhere.
fn guarded_ports() -> Vec<u16> {
    let state = state().lock().unwrap();
    let mut ports: BTreeSet<u16> = state.local_ports.clone();
    for (_, addresses) in state.fleet.values() {
        ports.extend(addresses.iter().map(|(_, port)| *port));
    }
    ports.into_iter().collect()
}

#[cfg(unix)]
fn read_interfaces() -> Vec<IpAddr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that freeifaddrs
    // releases below; each node is read only while the list is alive.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut cursor = list;
        while !cursor.is_null() {
            let address = (*cursor).ifa_addr;
            if !address.is_null() {
                match i32::from((*address).sa_family) {
                    libc::AF_INET => {
                        let v4 = &*(address as *const libc::sockaddr_in);
                        found.push(IpAddr::from(u32::from_be(v4.sin_addr.s_addr).to_be_bytes()));
                    }
                    libc::AF_INET6 => {
                        let v6 = &*(address as *const libc::sockaddr_in6);
                        found.push(IpAddr::from(v6.sin6_addr.s6_addr));
                    }
                    _ => {}
                }
            }
            cursor = (*cursor).ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(not(unix))]
fn read_interfaces() -> Vec<IpAddr> {
    Vec::new()
}

fn interfaces() -> Vec<IpAddr> {
    let now = Instant::now();
    {
        let state = state().lock().unwrap();
        if let Some((at, addresses)) = &state.interfaces {
            if now.duration_since(*at) < CACHE_FOR {
                return addresses.clone();
            }
        }
    }
    let addresses: Vec<IpAddr> = read_interfaces().into_iter().map(canonical).collect();
    state().lock().unwrap().interfaces = Some((now, addresses.clone()));
    addresses
}

fn is_local(ip: IpAddr) -> bool {
    let ip = canonical(ip);
    ip.is_loopback() || ip.is_unspecified() || interfaces().contains(&ip)
}

async fn resolve_fleet_host(host: &str, port: u16) -> Vec<IpAddr> {
    let now = Instant::now();
    if let Some((at, addresses)) = state().lock().unwrap().resolved.get(host) {
        if now.duration_since(*at) < CACHE_FOR {
            return addresses.clone();
        }
    }
    let lookup = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((host, port)),
    )
    .await;
    let addresses: Vec<IpAddr> = match lookup {
        Ok(Ok(found)) => found.map(|address| canonical(address.ip())).collect(),
        // A name that does not resolve now matches nothing now; it is
        // tried again after the cache time.
        _ => Vec::new(),
    };
    let mut state = state().lock().unwrap();
    if state.resolved.len() >= MAX_FLEET_NODES * 2 {
        state.resolved.clear();
    }
    state
        .resolved
        .insert(host.to_string(), (now, addresses.clone()));
    addresses
}

fn refusal_message(host: &str, port: u16, what: &str) -> String {
    REFUSED.fetch_add(1, Ordering::Relaxed);
    let shown = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    format!("{shown} is {what}; a Worker cannot connect to it")
}

/// Whether `host` (the name or literal the Worker gave) at `ip`:`port` is a
/// guarded listener. `None` lets the connection go.
pub async fn refused(host: &str, ip: IpAddr, port: u16) -> Option<String> {
    let ip = canonical(ip);
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let (local_port, fleet) = {
        let state = state().lock().unwrap();
        let fleet: Vec<String> = state
            .fleet
            .values()
            .flat_map(|(_, addresses)| addresses.iter())
            .filter(|(_, guarded)| *guarded == port)
            .map(|(name, _)| name.clone())
            .collect();
        (state.local_ports.contains(&port), fleet)
    };
    if local_port && is_local(ip) {
        return Some(refusal_message(
            &host,
            port,
            "this node's internal or peer listener",
        ));
    }
    for name in fleet {
        let matches = if name == host {
            true
        } else if let Ok(literal) = name.parse::<IpAddr>() {
            canonical(literal) == ip
        } else {
            resolve_fleet_host(&name, port).await.contains(&ip)
        };
        if matches {
            return Some(refusal_message(
                &host,
                port,
                "a fleet node's internal or peer listener",
            ));
        }
    }
    None
}

/// [`refused`] for a URL host before the client connects: an IP literal is
/// checked here, a name by the resolver (after [`note_destination`]) or by
/// [`connect_tcp`]. A name that is a fleet address is refused here already.
pub async fn refused_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let port = parsed.port_or_known_default()?;
    let host = match parsed.host()? {
        url::Host::Ipv4(ip) => return refused(&ip.to_string(), IpAddr::V4(ip), port).await,
        url::Host::Ipv6(ip) => return refused(&ip.to_string(), IpAddr::V6(ip), port).await,
        url::Host::Domain(domain) => domain.to_ascii_lowercase(),
    };
    note_destination(&host, port);
    let named = {
        let state = state().lock().unwrap();
        state.fleet.values().any(|(_, addresses)| {
            addresses
                .iter()
                .any(|(name, guarded)| *guarded == port && *name == host)
        })
    };
    named.then(|| refusal_message(&host, port, "a fleet node's internal or peer listener"))
}

/// The synchronous check of a redirect hop: IP literals against this node's
/// listeners and the fleet's literal or already resolved addresses. A name
/// is noted for the resolver, which checks it when the hop connects.
pub fn refused_redirect(url: &url::Url) -> Option<String> {
    let port = url.port_or_known_default()?;
    let ip = match url.host()? {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(domain) => {
            note_destination(domain, port);
            return None;
        }
    };
    let ip = canonical(ip);
    let state = state().lock().unwrap();
    let local_port = state.local_ports.contains(&port);
    let fleet_match = state.fleet.values().any(|(_, addresses)| {
        addresses.iter().any(|(name, guarded)| {
            *guarded == port
                && (name
                    .parse::<IpAddr>()
                    .is_ok_and(|literal| canonical(literal) == ip)
                    || state
                        .resolved
                        .get(name)
                        .is_some_and(|(_, found)| found.contains(&ip)))
        })
    });
    drop(state);
    if local_port && is_local(ip) {
        return Some(refusal_message(
            &ip.to_string(),
            port,
            "this node's internal or peer listener",
        ));
    }
    fleet_match.then(|| {
        refusal_message(
            &ip.to_string(),
            port,
            "a fleet node's internal or peer listener",
        )
    })
}

/// Resolve `host`:`port` and connect to the first address that answers,
/// refusing the whole name when any address it resolves to is guarded.
pub async fn connect_tcp(host: &str, port: u16) -> std::io::Result<tokio::net::TcpStream> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    for address in &addresses {
        if let Some(message) = refused(host, address.ip(), port).await {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                message,
            ));
        }
    }
    let mut last = None;
    for address in addresses {
        match tokio::net::TcpStream::connect(address).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{host} resolved to no address"),
        )
    }))
}

/// The resolver of the Worker fetch clients.
#[derive(Clone, Copy, Default)]
pub struct GuardedResolver;

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let ports = noted_ports(&host).unwrap_or_else(guarded_ports);
            for address in &addresses {
                for port in &ports {
                    if let Some(message) = refused(&host, address.ip(), *port).await {
                        return Err(
                            Box::new(Refused(message)) as Box<dyn std::error::Error + Send + Sync>
                        );
                    }
                }
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The `egress_guard` object of `/state`.
pub fn state_json() -> serde_json::Value {
    let state = state().lock().unwrap();
    serde_json::json!({
        "local_ports": state.local_ports.iter().collect::<Vec<_>>(),
        "fleet_addresses": state.fleet.values().map(|(_, addresses)| addresses.len()).sum::<usize>(),
        "refused": REFUSED.load(Ordering::Relaxed),
    })
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *state().lock().unwrap() = State::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the state is process-wide.
    #[tokio::test]
    async fn guarded_destinations() {
        reset_for_test();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        // Nothing guarded before the node binds its listeners.
        assert!(refused("127.0.0.1", loopback, 8081).await.is_none());

        protect_listener("0.0.0.0:8081".parse().unwrap());
        protect_listener("0.0.0.0:8443".parse().unwrap());
        observe_node("node-a", 10_000, "node-a.test:8081", None);
        observe_node("node-b", 10_000, "10.9.8.7:8081", Some("203.0.113.5:8443"));

        // This node's listeners on any of its addresses.
        for (host, ip) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.1.2.3", "127.1.2.3"),
            ("0.0.0.0", "0.0.0.0"),
            ("::1", "::1"),
            ("::ffff:127.0.0.1", "::ffff:127.0.0.1"),
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(refused(host, ip, 8081).await.is_some(), "{host}");
            assert!(refused(host, ip, 8443).await.is_some(), "{host}");
            // The runtime API and the public port stay reachable.
            assert!(refused(host, ip, 7070).await.is_none(), "{host}");
            assert!(refused(host, ip, 8080).await.is_none(), "{host}");
        }
        for ip in interfaces() {
            assert!(refused(&ip.to_string(), ip, 8081).await.is_some(), "{ip}");
        }

        // Another node's advertised addresses, by literal or by name.
        let b: IpAddr = "10.9.8.7".parse().unwrap();
        assert!(refused("10.9.8.7", b, 8081).await.is_some());
        assert!(refused("10.9.8.7", b, 8080).await.is_none());
        let b_peer: IpAddr = "203.0.113.5".parse().unwrap();
        assert!(refused("203.0.113.5", b_peer, 8443).await.is_some());
        assert!(refused("node-a.test", "192.0.2.1".parse().unwrap(), 8081)
            .await
            .is_some());
        assert!(refused_url("http://NODE-A.test:8081/shutdown")
            .await
            .is_some());
        assert!(refused_url("http://node-a.test:8080/").await.is_none());
        assert!(refused_url("http://127.0.0.1:8081/state").await.is_some());
        assert!(refused_url("http://[::1]:8443/").await.is_some());
        assert!(refused_url("http://127.0.0.1:7070/v1/health")
            .await
            .is_none());
        assert!(refused_url("https://example.com/").await.is_none());

        // Redirect hops.
        let hop = url::Url::parse("http://127.0.0.1:8081/shutdown").unwrap();
        assert!(refused_redirect(&hop).is_some());
        let hop = url::Url::parse("http://10.9.8.7:8081/").unwrap();
        assert!(refused_redirect(&hop).is_some());
        let hop = url::Url::parse("http://127.0.0.1:3000/").unwrap();
        assert!(refused_redirect(&hop).is_none());

        // A name that resolves to loopback: refused on a guarded port only.
        use reqwest::dns::Resolve;
        let resolver = GuardedResolver;
        note_destination("localhost", 8081);
        let refused_name = resolver
            .resolve("localhost".parse().unwrap())
            .await
            .err()
            .expect("localhost:8081 is refused");
        assert!(refused_name
            .to_string()
            .contains("internal or peer listener"));
        reset_noted();
        note_destination("localhost", 3000);
        assert!(resolver.resolve("localhost".parse().unwrap()).await.is_ok());
        // Without a note, every guarded port counts.
        reset_noted();
        assert!(resolver
            .resolve("localhost".parse().unwrap())
            .await
            .is_err());

        // Sockets.
        let error = connect_tcp("localhost", 8081).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        // An older lease does not replace a newer one.
        observe_node("node-b", 5_000, "10.0.0.1:8081", None);
        assert!(refused("10.9.8.7", b, 8081).await.is_some());
        reset_for_test();
    }

    fn reset_noted() {
        state().lock().unwrap().noted.clear();
    }
}
