// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Fork: authentication of the operator routes on the internal listener.
//!
//! Upstream serves `/state`, `/reload`, `/shutdown`, `/log-level`,
//! `/rebalance/*`, `/evict/`, `/cell/`, `/do/` and the reads under
//! `/introspect` and `/deployment` to anyone who reaches the internal
//! listener. Anything that can open a connection to it can stop the node,
//! among them the node's own Worker code (a `fetch` to `127.0.0.1:8081`).
//!
//! With `CELLD_OPERATOR_TOKEN` set, every route of the internal listener
//! except the peer protocol (`/peer/*`, `/runtime/*`, which verify the fleet
//! signature themselves) needs one of two proofs:
//!
//! - `Authorization: Bearer <CELLD_OPERATOR_TOKEN>`, what a supervisor on the
//!   same machine sends;
//! - the fleet signature of the peer protocol (`peer_auth`), bound to this
//!   node, what another node's operator tooling sends, since it holds the
//!   fleet secret but not this node's token.
//!
//! Without the variable nothing changes, so a supervisor that does not know
//! the variable keeps working with a new celld, and a new supervisor that
//! sets it and sends the token keeps working with an old celld, which
//! ignores both.

use axum::http::{HeaderMap, Method, StatusCode};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::peer_auth::PeerAuth;

pub const TOKEN_VARIABLE: &str = "CELLD_OPERATOR_TOKEN";
/// The shortest token accepted: 128 bits as hex.
pub const MIN_TOKEN_LEN: usize = 32;
pub const MAX_TOKEN_LEN: usize = 512;

/// Parse a token value. `None` (unset) leaves the routes open.
pub fn parse_token(value: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.len() < MIN_TOKEN_LEN || value.len() > MAX_TOKEN_LEN {
        anyhow::bail!(
            "{TOKEN_VARIABLE} must be {MIN_TOKEN_LEN} to {MAX_TOKEN_LEN} characters, not {}",
            value.len()
        );
    }
    if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        anyhow::bail!("{TOKEN_VARIABLE} must be printable ASCII without spaces");
    }
    Ok(Some(value.to_string()))
}

/// Check `CELLD_OPERATOR_TOKEN` at startup.
pub fn validate() -> anyhow::Result<()> {
    parse_token(crate::env_vars::value(TOKEN_VARIABLE)?.as_deref()).map(|_| ())
}

/// The configured token, read once. Startup has refused a bad value through
/// [`validate`], so a value that does not parse here cannot occur; it would
/// read as a token nobody knows, which refuses rather than opens.
pub fn configured() -> Option<&'static [u8; 32]> {
    static TOKEN: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    TOKEN
        .get_or_init(|| {
            let value = std::env::var(TOKEN_VARIABLE).ok()?;
            Some(match parse_token(Some(&value)) {
                Ok(_) => Sha256::digest(value.as_bytes()).into(),
                Err(_) => [0xff; 32],
            })
        })
        .as_ref()
}

/// Requests the gate refused since the process started.
pub static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `operator` object of `/state`.
pub fn state_json() -> serde_json::Value {
    serde_json::json!({
        "token_required": enforced(),
        "refused": REFUSED.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// Whether the internal listener asks for a proof at all.
pub fn enforced() -> bool {
    configured().is_some()
}

/// The routes that verify the fleet signature themselves, with the body and
/// the replay cache. The gate leaves them to it.
pub fn verifies_itself(path: &str) -> bool {
    path.starts_with("/peer/") || path.starts_with("/runtime/")
}

/// Why the gate refused a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Neither a token nor a signature.
    Missing,
    /// A token or a signature that does not verify.
    Invalid,
}

impl Refusal {
    pub fn status(&self) -> StatusCode {
        StatusCode::UNAUTHORIZED
    }

    pub fn body(&self) -> &'static str {
        match self {
            Self::Missing => {
                "{\"error\":\"operator_unauthorized\",\"message\":\"this route needs the operator token (Authorization: Bearer) or the fleet signature\"}"
            }
            Self::Invalid => {
                "{\"error\":\"operator_unauthorized\",\"message\":\"the operator token or the fleet signature did not verify\"}"
            }
        }
    }
}

fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(axum::http::header::AUTHORIZATION)?.as_bytes();
    let (scheme, token) = value.split_at(value.iter().position(|byte| *byte == b' ')?);
    scheme
        .eq_ignore_ascii_case(b"bearer")
        .then(|| token.trim_ascii())
}

fn token_matches(expected: &[u8; 32], presented: &[u8]) -> bool {
    let digest: [u8; 32] = Sha256::digest(presented).into();
    digest.ct_eq(expected).into()
}

fn signed(headers: &HeaderMap) -> bool {
    headers.contains_key("x-cells-peer-signature")
}

/// The gate of one request on the internal listener (and on the standby
/// listener of a node without a deployment).
///
/// `peer_auth` is `None` where the node has no fleet secret loaded (the
/// standby listener); only the token works there. A signature proves the
/// fleet secret, and the target binds it to this node, so a signed request
/// for another node is refused here as it is on the peer routes.
///
/// The signature check uses the head alone: these routes read no body that
/// a stranger could make large, and those that read one (`/log-level`, the
/// actions under `/introspect` and `/deployment`) either verify the whole
/// request again themselves or take a few bytes. A signed request on a
/// route without its own verification also enters the replay cache, so a
/// captured `POST /shutdown` cannot be sent twice.
pub fn authorize(
    token: Option<&[u8; 32]>,
    peer_auth: Option<&PeerAuth>,
    method: &Method,
    path_and_query: &str,
    headers: &HeaderMap,
) -> Result<(), Refusal> {
    let Some(expected) = token else {
        return Ok(());
    };
    let path = path_and_query.split('?').next().unwrap_or_default();
    if verifies_itself(path) {
        return Ok(());
    }
    if let Some(presented) = bearer(headers) {
        return if token_matches(expected, presented) {
            Ok(())
        } else {
            Err(Refusal::Invalid)
        };
    }
    if !signed(headers) {
        return Err(Refusal::Missing);
    }
    let Some(peer_auth) = peer_auth else {
        return Err(Refusal::Invalid);
    };
    // `/introspect` and `/deployment` verify their actions with the body
    // and the replay cache, so the gate must not spend the nonce first.
    let verified_again = path == "/introspect"
        || path.starts_with("/introspect/")
        || path == "/deployment"
        || path.starts_with("/deployment/");
    let checked = if verified_again {
        peer_auth.authenticate_head_for_self(method, path_and_query, headers)
    } else {
        peer_auth.authenticate_head_once(method, path_and_query, headers)
    };
    checked.map_err(|_| Refusal::Invalid)
}

/// [`authorize`] with the configured token, counted and logged at debug
/// level (a client that retries in a loop must not flood the log). Returns
/// the answer to send instead of serving the request.
pub fn refusal(
    peer_auth: Option<&PeerAuth>,
    method: &Method,
    path_and_query: &str,
    headers: &HeaderMap,
) -> Option<(StatusCode, &'static str)> {
    let refusal = authorize(configured(), peer_auth, method, path_and_query, headers).err()?;
    let count = REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    // The first refusal and then one in 1024 reach the info level.
    if count == 1 || count.is_multiple_of(1024) {
        tracing::info!(
            event = "operator_refused",
            method = %method,
            path = path_and_query.split('?').next().unwrap_or_default(),
            refused = count,
            "refused an operator request without the operator token or the fleet signature"
        );
    } else {
        tracing::debug!(
            event = "operator_refused",
            method = %method,
            path = path_and_query.split('?').next().unwrap_or_default(),
            refused = count,
            "refused an operator request"
        );
    }
    Some((refusal.status(), refusal.body()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn expected() -> [u8; 32] {
        Sha256::digest(TOKEN.as_bytes()).into()
    }

    fn with_bearer(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_str(value).unwrap(),
        );
        headers
    }

    fn auth() -> PeerAuth {
        PeerAuth::new([7; 32], "node-a").unwrap()
    }

    #[test]
    fn parse_token_rules() {
        assert_eq!(parse_token(None).unwrap(), None);
        assert!(parse_token(Some("")).is_err());
        assert!(parse_token(Some("short")).is_err());
        assert!(parse_token(Some(&format!("{TOKEN} x"))).is_err());
        assert!(parse_token(Some(&"a".repeat(MAX_TOKEN_LEN + 1))).is_err());
        assert_eq!(parse_token(Some(TOKEN)).unwrap().as_deref(), Some(TOKEN));
    }

    #[test]
    fn without_a_token_every_route_stays_open() {
        let headers = HeaderMap::new();
        for path in ["/shutdown", "/state", "/reload", "/do/x", "/log-level"] {
            assert_eq!(authorize(None, None, &Method::POST, path, &headers), Ok(()));
        }
    }

    #[test]
    fn with_a_token_the_operator_routes_need_a_proof() {
        let expected = expected();
        let none = HeaderMap::new();
        for path in [
            "/shutdown",
            "/shutdown?handoff=preserve",
            "/state",
            "/reload?soft=1",
            "/rebalance/pause",
            "/log-level",
            "/evict/x",
            "/cell/x",
            "/do/x",
            "/introspect",
            "/deployment",
            "/anything",
        ] {
            assert_eq!(
                authorize(Some(&expected), Some(&auth()), &Method::POST, path, &none),
                Err(Refusal::Missing),
                "{path}"
            );
            assert_eq!(
                authorize(
                    Some(&expected),
                    Some(&auth()),
                    &Method::POST,
                    path,
                    &with_bearer(&format!("Bearer {TOKEN}"))
                ),
                Ok(()),
                "{path}"
            );
            assert_eq!(
                authorize(
                    Some(&expected),
                    Some(&auth()),
                    &Method::POST,
                    path,
                    &with_bearer("Bearer 0123456789abcdef0123456789abcdeX")
                ),
                Err(Refusal::Invalid),
                "{path}"
            );
        }
        assert_eq!(
            authorize(
                Some(&expected),
                None,
                &Method::POST,
                "/shutdown",
                &with_bearer(&format!("bearer   {TOKEN}"))
            ),
            Ok(())
        );
        assert_eq!(
            authorize(
                Some(&expected),
                None,
                &Method::POST,
                "/shutdown",
                &with_bearer(&format!("Basic {TOKEN}"))
            ),
            Err(Refusal::Missing)
        );
    }

    #[test]
    fn the_peer_protocol_routes_verify_themselves() {
        let expected = expected();
        let none = HeaderMap::new();
        for path in ["/peer/probe", "/peer/log/seal", "/runtime/__D1:abc"] {
            assert_eq!(
                authorize(Some(&expected), None, &Method::POST, path, &none),
                Ok(())
            );
        }
    }

    #[test]
    fn a_fleet_signature_for_this_node_passes_once() {
        let expected = expected();
        let auth = auth();
        let signed = auth
            .signed_headers("POST", "/shutdown", b"", "node-a")
            .unwrap();
        assert_eq!(
            authorize(
                Some(&expected),
                Some(&auth),
                &Method::POST,
                "/shutdown",
                &signed
            ),
            Ok(())
        );
        // The nonce is spent: the same request again is a replay.
        assert_eq!(
            authorize(
                Some(&expected),
                Some(&auth),
                &Method::POST,
                "/shutdown",
                &signed
            ),
            Err(Refusal::Invalid)
        );
        // Bound to the path.
        let other = auth
            .signed_headers("POST", "/state", b"", "node-a")
            .unwrap();
        assert_eq!(
            authorize(
                Some(&expected),
                Some(&auth),
                &Method::POST,
                "/shutdown",
                &other
            ),
            Err(Refusal::Invalid)
        );
        // Bound to this node.
        let elsewhere = auth
            .signed_headers("POST", "/reload", b"", "node-b")
            .unwrap();
        assert_eq!(
            authorize(
                Some(&expected),
                Some(&auth),
                &Method::POST,
                "/reload",
                &elsewhere
            ),
            Err(Refusal::Invalid)
        );
        // Another fleet's secret.
        let stranger = PeerAuth::new([9; 32], "node-a")
            .unwrap()
            .signed_headers("POST", "/reload", b"", "node-a")
            .unwrap();
        assert_eq!(
            authorize(
                Some(&expected),
                Some(&auth),
                &Method::POST,
                "/reload",
                &stranger
            ),
            Err(Refusal::Invalid)
        );
        // No fleet secret loaded: only the token works.
        let fresh = auth
            .signed_headers("POST", "/shutdown", b"", "node-a")
            .unwrap();
        assert_eq!(
            authorize(Some(&expected), None, &Method::POST, "/shutdown", &fresh),
            Err(Refusal::Invalid)
        );
    }

    #[test]
    fn introspect_and_deployment_leave_the_nonce_to_their_own_check() {
        let expected = expected();
        let auth = auth();
        let path = "/introspect/cron/trigger?write=1";
        let signed = auth.signed_headers("POST", path, b"{}", "node-a").unwrap();
        assert_eq!(
            authorize(Some(&expected), Some(&auth), &Method::POST, path, &signed),
            Ok(())
        );
        // The route's own verify still accepts it once.
        assert!(auth
            .verify(&Method::POST, path, &signed, b"{}", "node-a")
            .is_ok());
        assert!(auth
            .verify(&Method::POST, path, &signed, b"{}", "node-a")
            .is_err());
    }
}
