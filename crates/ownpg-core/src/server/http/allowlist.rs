use axum::http::uri::Authority;
use axum::http::{HeaderMap, Uri, header};

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostPort {
    host: String,
    port: Option<u16>,
}

fn bare_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn host_port(text: &str) -> HostPort {
    let text = text.trim();
    match Authority::try_from(text) {
        Ok(authority) => HostPort {
            host: bare_host(authority.host()),
            port: authority.port_u16(),
        },
        Err(_) => HostPort {
            host: bare_host(text),
            port: None,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    source: HostPort,
}

fn origin(text: &str) -> Option<Origin> {
    let (scheme, rest) = text.trim().split_once("://")?;
    let authority = Authority::try_from(rest).ok()?;
    let scheme = scheme.to_ascii_lowercase();
    let implied = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    Some(Origin {
        source: HostPort {
            host: bare_host(authority.host()),
            port: authority.port_u16().or(implied),
        },
        scheme,
    })
}

fn origin_matches(allowed: &str, sent: &Origin) -> bool {
    let allowed = allowed.trim();
    let (base, any_port) = match allowed.strip_suffix(":*") {
        Some(base) => (base, true),
        None => (allowed, false),
    };
    let names_a_port = base
        .split_once("://")
        .and_then(|(_, rest)| Authority::try_from(rest).ok())
        .is_some_and(|authority| authority.port_u16().is_some());
    origin(base).is_some_and(|entry| {
        entry.scheme == sent.scheme
            && entry.source.host == sent.source.host
            && (any_port || !names_a_port || entry.source.port == sent.source.port)
    })
}

pub fn refusal(
    uri: &Uri,
    headers: &HeaderMap,
    allowed_hosts: &[String],
    allowed_origins: &[String],
) -> Option<&'static str> {
    let host = match headers.get(header::HOST) {
        Some(value) => value.to_str().ok(),
        None => uri.authority().map(Authority::as_str),
    };
    let Some(sent) = host.map(host_port) else {
        return Some("host_missing");
    };
    let is_host_allowed = allowed_hosts
        .iter()
        .map(|entry| host_port(entry))
        .any(|entry| entry.host == sent.host && (entry.port.is_none() || entry.port == sent.port));
    if !is_host_allowed {
        return Some("host_not_allowed");
    }
    let value = headers.get(header::ORIGIN)?;
    let is_origin_allowed = value.to_str().ok().is_some_and(|text| match origin(text) {
        Some(sent) => allowed_origins
            .iter()
            .any(|entry| origin_matches(entry, &sent)),
        None => {
            text.trim().eq_ignore_ascii_case("null")
                && allowed_origins
                    .iter()
                    .any(|entry| entry.trim().eq_ignore_ascii_case("null"))
        }
    });
    (!is_origin_allowed).then_some("origin_not_allowed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(host: Option<&str>, origin: Option<&str>) -> Option<&'static str> {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert(header::HOST, host.parse().unwrap());
        }
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
        }
        let allowed_hosts =
            ["localhost", "127.0.0.1", "::1", "db.example.com:8443"].map(str::to_owned);
        let allowed_origins = [
            "http://localhost:8765",
            "https://dash.example.com",
            "https://any.example.com:*",
        ]
        .map(str::to_owned);
        refusal(
            &Uri::from_static("/v1/tools/pg_run_write"),
            &headers,
            &allowed_hosts,
            &allowed_origins,
        )
    }

    #[test]
    fn a_rebound_or_missing_host_is_refused() {
        assert_eq!(check(Some("evil.example"), None), Some("host_not_allowed"));
        assert_eq!(
            check(Some("evil.example:8765"), None),
            Some("host_not_allowed")
        );
        assert_eq!(check(None, None), Some("host_missing"));
        assert_eq!(check(Some("127.0.0.1:8765"), None), None);
        assert_eq!(check(Some("LOCALHOST"), None), None);
        assert_eq!(check(Some("[::1]:8765"), None), None);
        assert_eq!(check(Some("db.example.com:8443"), None), None);
        assert_eq!(
            check(Some("db.example.com"), None),
            Some("host_not_allowed")
        );
    }

    #[test]
    fn an_origin_outside_the_list_is_refused() {
        let from = |origin: &str| check(Some("localhost:8765"), Some(origin));
        assert_eq!(from("http://localhost:8765"), None);
        assert_eq!(from("https://dash.example.com"), None);
        assert_eq!(from("https://any.example.com:9443"), None);
        for refused in [
            "http://localhost:9999",
            "http://dash.example.com",
            "https://evil.example",
            "null",
            "not an origin",
        ] {
            assert_eq!(from(refused), Some("origin_not_allowed"), "{refused}");
        }
    }
}
