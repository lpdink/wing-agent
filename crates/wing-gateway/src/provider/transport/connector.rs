use std::{env, io::Write as _, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{HeaderMap, HeaderValue, Uri};
use hyper_util::{
    client::{
        legacy::connect::proxy::SocksV5,
        proxy::matcher::{Intercept, Matcher},
    },
    rt::TokioIo,
};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::{Instant, sleep_until, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_util::task::TaskTracker;
use tower::{ServiceExt, service_fn};
use url::{Host, Url};

use crate::platform::resolve_host;

use super::{
    http_client::{Clocks, Connection, Error},
    http1::{self, Input},
};

pub(super) trait Socket: AsyncRead + AsyncWrite + Send + Unpin {
    fn tcp(&self) -> &TcpStream;
}

impl Socket for TcpStream {
    fn tcp(&self) -> &TcpStream {
        self
    }
}

impl<T: Socket> Socket for TlsStream<T> {
    fn tcp(&self) -> &TcpStream {
        self.get_ref().0.tcp()
    }
}

pub(super) struct Connector {
    pub(super) endpoint: Url,
    origin: Uri,
    proxy: Option<Intercept>,
    tls: TlsConnector,
    pub(super) clocks: Clocks,
}

impl Connector {
    pub(super) fn new(endpoint: &Url, clocks: Clocks) -> Result<Self, Error> {
        let origin = endpoint[..url::Position::BeforePath]
            .parse()
            .map_err(|_| Error::Connect)?;
        let proxy = proxy_for(endpoint, &origin);
        let crypto = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        let config = ClientConfig::builder_with_provider(crypto.clone())
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::Connect)?;
        let file = env::var_os("SSL_CERT_FILE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let dir = env::var_os("SSL_CERT_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let config = if file.is_some() || dir.is_some() {
            let certs = rustls_native_certs::load_certs_from_paths(
                file.as_deref(),
                dir.as_deref().filter(|_| file.is_none()),
            );
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(certs.certs);
            if file.is_some() && roots.is_empty() {
                return Err(Error::Connect);
            }
            config.with_root_certificates(roots)
        } else {
            let verifier =
                rustls_platform_verifier::Verifier::new(crypto).map_err(|_| Error::Connect)?;
            config
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
        };
        let mut config = config.with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = TlsConnector::from(Arc::new(config));
        Ok(Self {
            endpoint: endpoint.clone(),
            origin,
            proxy,
            tls,
            clocks,
        })
    }

    pub(super) fn forward_proxy(&self) -> Option<&Intercept> {
        self.proxy.as_ref().filter(|proxy| {
            self.origin.scheme_str() == Some("http")
                && matches!(proxy.uri().scheme_str(), Some("http" | "https"))
        })
    }

    pub(super) fn proxy_secrets(&self) -> Vec<String> {
        let Some(proxy) = &self.proxy else {
            return Vec::new();
        };
        if let Some((user, password)) = proxy.raw_auth() {
            return [format!("{user}:{password}"), password.to_owned()]
                .into_iter()
                .filter(|secret| !secret.is_empty())
                .collect();
        }
        let Some(token) = proxy
            .basic_auth()
            .and_then(|auth| auth.to_str().ok())
            .and_then(|auth| auth.strip_prefix("Basic "))
        else {
            return Vec::new();
        };
        let mut secrets = vec![token.to_owned()];
        if let Some(clear) = STANDARD
            .decode(token)
            .ok()
            .and_then(|clear| String::from_utf8(clear).ok())
        {
            if let Some((_, password)) = clear.split_once(':')
                && !password.is_empty()
            {
                secrets.push(password.to_owned());
            }
            secrets.push(clear);
        }
        secrets
    }

    pub(super) async fn open(
        &self,
        headers: &HeaderMap,
        tracker: &TaskTracker,
    ) -> Result<Connection, Error> {
        let mut input = Input::default();
        let secure = self.origin.scheme_str() == Some("https");
        let mut io: Box<dyn Socket> = if let Some(proxy) = &self.proxy {
            match proxy.uri().scheme_str() {
                Some("socks5" | "socks5h") => {
                    let port = self
                        .endpoint
                        .port_or_known_default()
                        .ok_or(Error::Connect)?;
                    let authority = format!("{}:{port}", self.origin.host().ok_or(Error::Connect)?);
                    let dest = origin_with_port(
                        self.origin.scheme_str().ok_or(Error::Connect)?,
                        &authority,
                    )?;
                    let proxy_dest = if proxy.uri().port_u16().is_some() {
                        proxy.uri().clone()
                    } else {
                        let host = proxy.uri().host().ok_or(Error::Connect)?;
                        origin_with_port("socks5", &format!("{host}:1080"))?
                    };
                    let stream = dial(&proxy_dest, self.clocks.connect, tracker).await?;
                    let mut stream = Some(TokioIo::new(stream));
                    let tcp = service_fn(move |_| {
                        std::future::ready(stream.take().ok_or(Error::Connect))
                    });
                    let mut socks = SocksV5::new(proxy_dest, tcp);
                    if let Some((user, password)) = proxy.raw_auth() {
                        socks = socks.with_auth(user.into(), password.into());
                    }
                    let stream = socks.oneshot(dest).await.map_err(|_| Error::Connect)?;
                    Box::new(stream.into_inner()) as Box<dyn Socket>
                }
                Some("http" | "https") => {
                    let mut io: Box<dyn Socket> =
                        Box::new(dial(proxy.uri(), self.clocks.connect, tracker).await?);
                    if proxy.uri().scheme_str() == Some("https") {
                        io = self.secure(proxy.uri(), io).await?;
                    }
                    if secure {
                        let authority = proxy_target(&self.origin)?;
                        let mut request = Vec::new();
                        write!(
                            request,
                            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"
                        )
                        .expect("write to Vec");
                        if let Some(agent) = headers.get(http::header::USER_AGENT) {
                            field(&mut request, "user-agent", agent);
                        }
                        if let Some(auth) = proxy.basic_auth() {
                            field(&mut request, "proxy-authorization", auth);
                        }
                        request.extend_from_slice(b"\r\n");
                        http1::upload(&mut io, self.clocks.write, &request, &[]).await?;
                        let head = input.head(&mut io, self.clocks.read).await?;
                        if !head.status.is_success() || !input.is_empty() {
                            return Err(Error::Connect);
                        }
                    }
                    io
                }
                _ => return Err(Error::Connect),
            }
        } else {
            Box::new(dial(&self.origin, self.clocks.connect, tracker).await?)
        };
        if secure {
            io = self.secure(&self.origin, io).await?;
        }
        Ok(Connection { io, input })
    }

    async fn secure(&self, dest: &Uri, io: Box<dyn Socket>) -> Result<Box<dyn Socket>, Error> {
        let host = dest.host().ok_or(Error::Connect)?;
        let name = ServerName::try_from(
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
        )
        .map_err(|_| Error::Connect)?;
        let stream = self.connecting(self.tls.connect(name, io)).await?;
        Ok(Box::new(stream))
    }

    async fn connecting<T, E>(
        &self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, Error> {
        timeout(self.clocks.connect, operation)
            .await
            .map_err(|_| Error::Timeout("HTTP connect"))?
            .map_err(|_| Error::Connect)
    }
}

impl Socket for Box<dyn Socket> {
    fn tcp(&self) -> &TcpStream {
        (**self).tcp()
    }
}

fn proxy_target(dest: &Uri) -> Result<String, Error> {
    Ok(format!(
        "{}:{}",
        dest.host().ok_or(Error::Connect)?,
        dest.port_u16().unwrap_or(443)
    ))
}

pub(super) fn field(request: &mut Vec<u8>, name: &str, value: &HeaderValue) {
    request.extend_from_slice(name.as_bytes());
    request.extend_from_slice(b": ");
    request.extend_from_slice(value.as_bytes());
    request.extend_from_slice(b"\r\n");
}

fn origin_with_port(scheme: &str, authority: &str) -> Result<Uri, Error> {
    Uri::builder()
        .scheme(scheme)
        .authority(authority)
        .path_and_query("/")
        .build()
        .map_err(|_| Error::Connect)
}

fn env_proxy(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .or_else(|| {
            if name == "http_proxy" && env::var_os("REQUEST_METHOD").is_some() {
                None
            } else {
                env::var(name.to_ascii_uppercase()).ok()
            }
        })
        .filter(|value| !value.is_empty())
}

fn proxy_for(url: &Url, origin: &Uri) -> Option<Intercept> {
    if env_proxy("no_proxy")
        .is_some_and(|list| list.split(',').any(|rule| bypass(url, rule.trim())))
    {
        return None;
    }
    let mut matcher = Matcher::builder();
    let http = env_proxy("http_proxy");
    let https = env_proxy("https_proxy");
    let all = env_proxy("all_proxy");
    if http.is_none() && https.is_none() && all.is_none() {
        return Matcher::from_system().intercept(origin);
    }
    if let Some(http) = http {
        matcher = matcher.http(http);
    }
    if let Some(https) = https {
        matcher = matcher.https(https);
    }
    if let Some(all) = all {
        matcher = matcher.all(all);
    }
    matcher.build().intercept(origin)
}

fn bypass(target: &Url, rule: &str) -> bool {
    if rule == "*" {
        return true;
    }
    if rule.is_empty() {
        return false;
    }
    let (form, exact) = if rule.contains("://") {
        (rule.to_owned(), true)
    } else if rule.parse::<std::net::Ipv6Addr>().is_ok() {
        (format!("all://[{rule}]"), true)
    } else {
        (format!("all://{rule}"), false)
    };
    let Ok(pattern) = Url::parse(&form) else {
        return false;
    };
    if (pattern.scheme() != "all" && pattern.scheme() != target.scheme())
        || pattern
            .port()
            .is_some_and(|port| Some(port) != target.port())
    {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    let Some(rule_host) = pattern.host_str() else {
        return false;
    };
    let rule_host = rule_host.to_ascii_lowercase();
    if rule_host == "*" {
        return true;
    }
    if let Some(domain) = rule_host
        .strip_prefix("*.")
        .or_else(|| rule_host.strip_prefix('.'))
    {
        return host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'));
    }
    let wildcard = rule_host.strip_prefix('*');
    let domain = wildcard.unwrap_or(&rule_host);
    if exact && wildcard.is_none()
        || matches!(target.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)))
        || domain.eq_ignore_ascii_case("localhost")
    {
        return host.eq_ignore_ascii_case(domain);
    }
    host.eq_ignore_ascii_case(domain)
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

async fn dial(uri: &Uri, clock: Duration, tracker: &TaskTracker) -> Result<TcpStream, Error> {
    let hostname = uri
        .host()
        .ok_or(Error::Connect)?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        });
    timeout(clock, async {
        let mut addresses = resolve_host(hostname, port, tracker)
            .await
            .map_err(Error::Io)?;
        prefer_families(&mut addresses);
        race_addresses(addresses).await
    })
    .await
    .map_err(|_| Error::Timeout("HTTP connect"))?
}

fn prefer_families(addresses: &mut [SocketAddr]) {
    if let Some(ipv6) = addresses.iter().position(SocketAddr::is_ipv6) {
        addresses[..=ipv6].rotate_right(1);
        if let Some(ipv4) = addresses[1..].iter().position(SocketAddr::is_ipv4) {
            addresses[1..=ipv4 + 1].rotate_right(1);
        }
    }
}

async fn race_addresses(addresses: Vec<SocketAddr>) -> Result<TcpStream, Error> {
    const STAGGER: Duration = Duration::from_millis(250);
    let mut addresses = addresses.into_iter().enumerate().peekable();
    let Some((mut latest, first)) = addresses.next() else {
        return Err(Error::Connect);
    };
    let mut pending = FuturesUnordered::new();
    pending.push(connect_address(latest, first));
    let mut start_at = Instant::now() + STAGGER;
    loop {
        tokio::select! {
            Some((index, result)) = pending.next(), if !pending.is_empty() => {
                if let Ok(stream) = result { return Ok(stream); }
                if latest == index { start_at = Instant::now(); }
            }
            () = sleep_until(start_at), if addresses.peek().is_some() => {
                let (index, address) = addresses.next().expect("available DNS address");
                latest = index;
                pending.push(connect_address(index, address));
                start_at = Instant::now() + STAGGER;
            }
            else => return Err(Error::Connect),
        }
    }
}

async fn connect_address(index: usize, address: SocketAddr) -> (usize, std::io::Result<TcpStream>) {
    let result = async {
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
    .await;
    (index, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpSocket},
    };

    #[tokio::test]
    async fn first_poll_starts_the_dial_and_dropping_it_closes_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut dial = Box::pin(race_addresses(vec![listener.local_addr().unwrap()]));
        let first_poll = futures_util::poll!(&mut dial);
        let (mut peer, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("the first poll started the TCP handshake")
            .unwrap();

        drop(first_poll);
        drop(dial);
        assert_eq!(
            timeout(Duration::from_secs(2), peer.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[test]
    fn no_proxy_rules_match_ip_wildcard_and_delimit_dns_suffixes() {
        for (url, rule, expected) in [
            ("http://127.0.0.1:1234", "*", true),
            ("http://127.0.0.1:1234", "http://127.0.0.1:1234", true),
            ("https://127.0.0.1:1234", "http://127.0.0.1:1234", false),
            ("http://127.0.0.1:1234", "127.0.0.1:1235", false),
            ("http://[::1]:1234", "::1", true),
            ("http://example.test", ".example.test", false),
            ("http://sub.example.test", ".ExAmPlE.test", true),
            ("http://fakeexample.test", "example.test", false),
            ("http://sub.example.test", "example.test", true),
        ] {
            assert_eq!(
                bypass(&Url::parse(url).unwrap(), rule),
                expected,
                "{url} {rule}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pending_ipv4_address_does_not_consume_the_tcp_clock() {
        let blocked = TcpSocket::new_v4().unwrap();
        blocked.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let blocked = blocked.listen(0).unwrap();
        let blocked_addr = blocked.local_addr().unwrap();
        let _backlog = TcpStream::connect(blocked_addr).await.unwrap();
        assert!(
            timeout(Duration::from_millis(80), TcpStream::connect(blocked_addr))
                .await
                .is_err()
        );
        let ready = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ready_addr = ready.local_addr().unwrap();
        let started = Instant::now();
        let connected = timeout(
            Duration::from_secs(2),
            race_addresses(vec![blocked_addr, ready_addr]),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(connected.peer_addr().unwrap(), ready_addr);
        assert_eq!(
            ready.accept().await.unwrap().1,
            connected.local_addr().unwrap()
        );
    }
}
