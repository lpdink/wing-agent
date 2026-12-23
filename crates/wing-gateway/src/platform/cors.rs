use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::policy::{RequestPolicy, is_loopback, is_ws_upgrade};

const METHODS: &[&str] = &["GET", "POST", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const HEADERS: &str = "Accept, Accept-Language, Authorization, Content-Language, Content-Type, X-API-Key, X-Client-Id";
const EXPOSE: &str = "Content-Range, Content-Disposition, ETag, Accept-Ranges";
const PRIVATE_NETWORK: &str = "access-control-request-private-network";

pub(super) async fn apply(
    State(policy): State<RequestPolicy>,
    request: Request,
    next: Next,
) -> Response {
    if is_ws_upgrade(&request) {
        return next.run(request).await;
    }
    let origin = request.headers().get(header::ORIGIN).cloned();
    let wildcard = policy.origins.iter().any(|origin| origin == "*");
    let reflected = origin.as_ref().filter(|value| {
        value.to_str().is_ok_and(|origin| {
            policy.origins.iter().any(|allowed| allowed == origin)
                || (is_loopback(&policy.host) && http_loopback_origin(origin))
        })
    });
    if request.method() == Method::OPTIONS
        && origin.is_some()
        && let Some(method) = request.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight(request.headers(), method, wildcard, reflected);
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if origin.is_some() {
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSE),
        );
        if wildcard {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            return response;
        }
        if let Some(origin) = reflected {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        }
    }
    append_vary(headers, "Origin");
    response
}

fn preflight(
    headers: &HeaderMap,
    method: &HeaderValue,
    wildcard: bool,
    reflected: Option<&HeaderValue>,
) -> Response {
    let mut failures = Vec::new();
    if !wildcard && reflected.is_none() {
        failures.push("origin");
    }
    if !method
        .to_str()
        .is_ok_and(|method| METHODS.contains(&method))
    {
        failures.push("method");
    }
    if headers
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .is_some_and(|header| {
            !header.to_str().is_ok_and(|value| {
                value.split(',').all(|name| {
                    HEADERS
                        .split(", ")
                        .any(|allowed| allowed.eq_ignore_ascii_case(name.trim()))
                })
            })
        })
    {
        failures.push("headers");
    }
    if headers.contains_key(PRIVATE_NETWORK) {
        failures.push("private-network");
    }
    let mut response = if failures.is_empty() {
        "OK".into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            format!("Disallowed CORS {}", failures.join(", ")),
        )
            .into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PATCH, DELETE, HEAD, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(HEADERS),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    if wildcard {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    } else if let Some(origin) = reflected {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    }
    response
}

pub(super) fn append_vary(headers: &mut HeaderMap, token: &'static str) {
    let mut fields: Vec<_> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    if fields
        .iter()
        .flat_map(|field| field.split(','))
        .any(|field| field.trim().eq_ignore_ascii_case(token))
    {
        return;
    }
    fields.push(token);
    if let Ok(value) = HeaderValue::from_str(&fields.join(", ")) {
        headers.insert(header::VARY, value);
    }
}

fn http_loopback_origin(origin: &str) -> bool {
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"].into_iter().any(|host| {
        authority.strip_prefix(host).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
    })
}

fn host_port(authority: &str) -> Option<(String, Option<u16>)> {
    if authority.contains('@') {
        return None;
    }
    let parsed: Authority = authority.parse().ok()?;
    let host = parsed.host();
    let port = if authority.len() == host.len() {
        None
    } else {
        let value = authority.get(host.len()..)?.strip_prefix(':')?;
        if value.is_empty() {
            None
        } else {
            Some(value.parse().ok()?)
        }
    };
    let name = if let Some(ip) = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        ip.split('%').next()?.parse::<std::net::Ipv6Addr>().ok()?;
        ip
    } else {
        host
    };
    Some((name.to_ascii_lowercase(), port))
}

pub(super) fn ws_origin_allowed(headers: &HeaderMap, origins: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    if origins
        .iter()
        .any(|allowed| allowed == "*" || allowed.as_bytes() == origin.as_bytes())
    {
        return true;
    }
    let Some(origin) = origin.to_str().ok() else {
        return false;
    };
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.contains(['/', '?', '#'])
    {
        return false;
    }
    let Some((origin_host, origin_port)) = host_port(authority) else {
        return false;
    };
    if is_loopback(&origin_host) {
        return true;
    }
    headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(host_port)
        .is_some_and(|(host, port)| host == origin_host && port == origin_port)
}
