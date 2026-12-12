//! Fork: `request.cf` fields a trusted proxy in front of celld vouches for.
//! `CELLD_CF_COUNTRY_HEADER` names a request header (firecell's runtime sets
//! `cf-ipcountry` from its GeoIP lookup and removes a client's own); its
//! value becomes `request.cf.country` of a request that arrives on the
//! public listener. Unset, the default, keeps `request.cf` empty, because a
//! client can send any header to a celld without such a proxy.

use std::sync::OnceLock;

pub const COUNTRY_VARIABLE: &str = "CELLD_CF_COUNTRY_HEADER";

fn parse_name(raw: &str) -> anyhow::Result<String> {
    let name = raw.trim().to_ascii_lowercase();
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{COUNTRY_VARIABLE} must be a header name"
    );
    Ok(name)
}

pub fn validate() -> anyhow::Result<()> {
    match std::env::var(COUNTRY_VARIABLE) {
        Ok(raw) if !raw.is_empty() => parse_name(&raw).map(|_| ()),
        _ => Ok(()),
    }
}

fn country_header() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| {
        std::env::var(COUNTRY_VARIABLE)
            .ok()
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| parse_name(&raw).ok())
    })
    .as_deref()
}

/// A country code as Cloudflare writes it: two letters, or `XX` and `T1`.
fn country_value(raw: &str) -> Option<String> {
    let value = raw.trim().to_ascii_uppercase();
    (value.len() == 2 && value.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(value)
}

fn country_in(name: &str, headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| country_value(value))
}

/// The `request.cf` object of an incoming request, as JSON, or None for `{}`.
pub fn incoming_cf(headers: &[(String, String)]) -> Option<String> {
    let country = country_in(country_header()?, headers)?;
    Some(serde_json::json!({ "country": country }).to_string())
}

#[cfg(test)]
mod tests {
    use super::{country_in, parse_name};

    #[test]
    fn header_name_and_value() {
        assert_eq!(parse_name(" CF-IPCountry ").unwrap(), "cf-ipcountry");
        assert!(parse_name("").is_err());
        assert!(parse_name("a b").is_err());
        let headers = vec![
            ("host".to_string(), "x".to_string()),
            ("cf-ipcountry".to_string(), "de".to_string()),
        ];
        assert_eq!(country_in("cf-ipcountry", &headers).as_deref(), Some("DE"));
        assert_eq!(country_in("x-country", &headers), None);
        let bad = vec![("cf-ipcountry".to_string(), "Germany".to_string())];
        assert_eq!(country_in("cf-ipcountry", &bad), None);
    }
}
