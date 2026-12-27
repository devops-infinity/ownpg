use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Uri, header};

use crate::config::{Origin as Source, Resolved};
use crate::local_network::bare_host;
pub use crate::local_network::is_local_name;

pub(crate) fn is_local_origin(origin_header: &HeaderValue) -> bool {
    origin_header
        .to_str()
        .ok()
        .and_then(origin)
        .is_some_and(|sent| {
            matches!(sent.scheme.as_str(), "http" | "https") && is_local_name(&sent.source.host)
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostPort {
    host: String,
    port: Option<u16>,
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

fn sent_host<'a>(uri: &'a Uri, headers: &'a HeaderMap) -> Option<&'a str> {
    match headers.get(header::HOST) {
        Some(value) => value.to_str().ok(),
        None => uri.authority().map(Authority::as_str),
    }
}

fn is_listed_host(sent: &HostPort, hosts: &[String]) -> bool {
    hosts
        .iter()
        .map(|listed_host| host_port(listed_host))
        .any(|listed_host| {
            listed_host.host == sent.host
                && (listed_host.port.is_none() || listed_host.port == sent.port)
        })
}

fn is_listed_origin(origin_header: &HeaderValue, origins: &[String]) -> bool {
    origin_header
        .to_str()
        .ok()
        .is_some_and(|text| match origin(text) {
            Some(sent) => origins
                .iter()
                .any(|listed_origin| origin_matches(listed_origin, &sent)),
            None => {
                text.trim().eq_ignore_ascii_case("null")
                    && origins
                        .iter()
                        .any(|listed_origin| listed_origin.trim().eq_ignore_ascii_case("null"))
            }
        })
}

pub const ORIGIN_REFUSED: &str = "origin_not_allowed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithoutAList {
    Anyone,
    LocalOnly,
}

#[must_use]
pub fn refusal(
    uri: &Uri,
    headers: &HeaderMap,
    hosts: &Resolved<Vec<String>>,
    origins: &Resolved<Vec<String>>,
    without_a_list: WithoutAList,
) -> Option<&'static str> {
    let is_open = without_a_list == WithoutAList::Anyone;
    let has_host_list = hosts.origin != Source::Preset;
    if has_host_list || !is_open {
        let Some(sent) = sent_host(uri, headers).map(host_port) else {
            return Some("host_missing");
        };
        let is_admitted =
            is_listed_host(&sent, &hosts.value) || (!has_host_list && is_local_name(&sent.host));
        if !is_admitted {
            return Some("host_not_allowed");
        }
    }
    let has_origin_list = origins.origin != Source::Preset;
    if !has_origin_list && is_open {
        return None;
    }
    let origin_header = headers.get(header::ORIGIN)?;
    let is_admitted = is_listed_origin(origin_header, &origins.value)
        || (!has_origin_list && is_local_origin(origin_header));
    (!is_admitted).then_some(ORIGIN_REFUSED)
}

#[must_use]
pub fn way_in(reason: &str, has_host_list: bool, requires_token: bool) -> String {
    if reason == ORIGIN_REFUSED {
        return "Open the page from an address that this server accepts, or ask the operator to add its origin to OWNPG_ALLOWED_ORIGINS.".to_owned();
    }
    match (has_host_list, requires_token) {
        (true, true) => "Call the server by a name in OWNPG_ALLOWED_HOSTS, or ask the operator to add this one there.",
        (true, false) => "Call the server by a name in OWNPG_ALLOWED_HOSTS. A name outside this machine also needs a start with `--auth bearer` or `--auth oauth`.",
        (false, true) => "Call the server by a local address, or ask the operator to set OWNPG_PUBLIC_URL to the address that clients use, or to add the name to OWNPG_ALLOWED_HOSTS.",
        (false, false) => "Call the server by localhost or by a name of the local network. To serve it under a public name, the operator starts it with `--auth bearer` or `--auth oauth` and sets OWNPG_PUBLIC_URL.",
    }
    .to_owned()
}

pub fn admit_local(
    uri: &Uri,
    headers: &mut HeaderMap,
    hosts: &Resolved<Vec<String>>,
    origins: &Resolved<Vec<String>>,
) {
    let is_local_host = hosts.origin == Source::Preset
        && sent_host(uri, headers)
            .map(host_port)
            .is_some_and(|sent| !is_listed_host(&sent, &hosts.value) && is_local_name(&sent.host));
    if is_local_host && let Some(listed) = hosts.value.first().and_then(|name| name.parse().ok()) {
        headers.insert(header::HOST, listed);
    }
    let is_local_page = origins.origin == Source::Preset
        && headers.get(header::ORIGIN).is_some_and(|origin_header| {
            !is_listed_origin(origin_header, &origins.value) && is_local_origin(origin_header)
        });
    if is_local_page {
        headers.remove(header::ORIGIN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(host: Option<&str>, origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert(header::HOST, host.parse().unwrap());
        }
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
        }
        headers
    }

    fn hosts(source: Source) -> Resolved<Vec<String>> {
        let names = ["localhost", "127.0.0.1", "::1", "db.example.com:8443"];
        Resolved::new(names.map(str::to_owned).to_vec(), source)
    }

    fn origins(source: Source) -> Resolved<Vec<String>> {
        let names = [
            "http://localhost:8765",
            "https://dash.example.com",
            "https://any.example.com:*",
        ];
        Resolved::new(names.map(str::to_owned).to_vec(), source)
    }

    fn check(host: Option<&str>, origin: Option<&str>) -> Option<&'static str> {
        refusal(
            &Uri::from_static("/v1/tools/pg_run_write"),
            &headers(host, origin),
            &hosts(Source::Environment),
            &origins(Source::Environment),
            WithoutAList::Anyone,
        )
    }

    #[test]
    fn without_a_list_and_without_a_token_only_local_names_and_pages_come_in() {
        let sent = |host: Option<&str>, origin: Option<&str>| {
            refusal(
                &Uri::from_static("/v1/tools/pg_run_write"),
                &headers(host, origin),
                &hosts(Source::Preset),
                &origins(Source::Preset),
                WithoutAList::LocalOnly,
            )
        };
        for host in LOCAL {
            let page = format!("http://{host}:3000");
            assert_eq!(sent(Some(host), Some(&page)), None, "{host}");
        }
        assert_eq!(sent(Some("db.example.com:8443"), None), None, "listed");
        assert_eq!(sent(None, None), Some("host_missing"));
        for host in ["evil.example", "evil.example:8765", "8.8.8.8"] {
            assert_eq!(sent(Some(host), None), Some("host_not_allowed"), "{host}");
        }
        for origin in ["https://evil.example", "null", "not an origin"] {
            let refused = sent(Some("127.0.0.1:8765"), Some(origin));
            assert_eq!(refused, Some(ORIGIN_REFUSED), "{origin}");
        }
    }

    #[test]
    fn every_refused_source_is_told_a_way_that_its_server_accepts() {
        for has_host_list in [true, false] {
            for requires_token in [true, false] {
                let host = way_in("host_not_allowed", has_host_list, requires_token);
                let names_the_list = host.contains("OWNPG_ALLOWED_HOSTS");
                assert_eq!(names_the_list, has_host_list || requires_token, "{host}");
                assert_eq!(host.contains("--auth"), !requires_token, "{host}");
                assert_eq!(host.contains("OWNPG_PUBLIC_URL"), !has_host_list, "{host}");
                let origin = way_in(ORIGIN_REFUSED, has_host_list, requires_token);
                assert!(origin.contains("OWNPG_ALLOWED_ORIGINS"), "{origin}");
            }
        }
    }

    #[test]
    fn with_a_token_rest_accepts_any_host_and_origin_until_the_operator_sets_a_list() {
        let open = |host: Option<&str>, origin: Option<&str>| {
            refusal(
                &Uri::from_static("/metrics"),
                &headers(host, origin),
                &hosts(Source::Preset),
                &origins(Source::Preset),
                WithoutAList::Anyone,
            )
        };
        assert_eq!(open(Some("metrics.example.com"), None), None);
        assert_eq!(open(None, None), None);
        assert_eq!(
            open(Some("db.example.org"), Some("https://app.example.org")),
            None
        );
        let only_hosts = refusal(
            &Uri::from_static("/metrics"),
            &headers(Some("localhost"), Some("https://app.example.org")),
            &hosts(Source::Profile),
            &origins(Source::Preset),
            WithoutAList::Anyone,
        );
        assert_eq!(only_hosts, None);
    }

    #[test]
    fn a_host_outside_a_set_list_is_refused() {
        assert_eq!(check(Some("evil.example"), None), Some("host_not_allowed"));
        assert_eq!(
            check(Some("evil.example:8765"), None),
            Some("host_not_allowed")
        );
        assert_eq!(check(Some("192.168.1.5"), None), Some("host_not_allowed"));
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
    fn an_origin_outside_a_set_list_is_refused() {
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

    const LOCAL: [&str; 22] = [
        "localhost",
        "app.localhost",
        "127.0.0.1",
        "127.8.8.8",
        "10.1.2.3",
        "172.16.0.9",
        "172.31.255.1",
        "192.168.1.5",
        "169.254.10.1",
        "100.64.0.1",
        "100.127.0.1",
        "[::1]",
        "[fd12:3456::1]",
        "[fe80::1]",
        "[::ffff:192.168.1.5]",
        "nas",
        "PRINTER.local",
        "db.lan",
        "db.home",
        "db.home.arpa",
        "db.internal",
        "db.corp.localdomain",
    ];

    #[test]
    fn a_local_address_or_name_is_told_from_a_public_one() {
        for host in LOCAL {
            assert!(is_local_name(host), "{host}");
        }
        assert!(is_local_name("db.corp"));
        assert!(is_local_name("db.lan."));
        for host in [
            "evil.example",
            "local.example.com",
            "notlocal",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "192.169.1.1",
            "[2001:db8::1]",
            "[::ffff:8.8.8.8]",
            "192.168.1.5.evil.example",
            "lan.evil.example",
            "",
        ] {
            assert_eq!(is_local_name(host), host == "notlocal", "{host}");
        }
    }

    #[test]
    fn mcp_gets_a_listed_name_for_a_local_one_and_a_public_one_as_it_came() {
        let passed = |host: &str, origin: &str, source: Source| {
            let mut headers = headers(Some(host), Some(origin));
            admit_local(
                &Uri::from_static("/mcp"),
                &mut headers,
                &hosts(source),
                &origins(source),
            );
            (
                headers[header::HOST].to_str().unwrap().to_owned(),
                headers
                    .get(header::ORIGIN)
                    .map(|header_value| header_value.to_str().unwrap().to_owned()),
            )
        };
        for host in LOCAL {
            let address = format!("{host}:8765");
            let page = format!("http://{host}:3000");
            let (shown, origin) = passed(&address, &page, Source::Preset);
            assert!(
                is_listed_host(&host_port(&shown), &hosts(Source::Preset).value),
                "{host}"
            );
            assert_eq!(origin, None, "{host}");
        }
        let public = passed("evil.example:8765", "https://evil.example", Source::Preset);
        assert_eq!(public.0, "evil.example:8765");
        assert_eq!(public.1.as_deref(), Some("https://evil.example"));
        let set = passed("192.168.1.5", "http://192.168.1.5", Source::Environment);
        assert_eq!(set.0, "192.168.1.5");
        assert_eq!(set.1.as_deref(), Some("http://192.168.1.5"));
    }
}
