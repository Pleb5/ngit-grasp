//! Per-run transport policy shared by the audit CLI and probe.
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::pinned_proxy::PinnedSocksProxy;
use anyhow::{anyhow, bail, Context, Result};

/// Public checks require TLS and public addresses. Local checks accept only
/// localhost or literal loopback addresses and can use plaintext.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetworkMode {
    #[default]
    Public,
    Local,
}

/// The address set is resolved once and retained across all transports and
/// reconnects for the lifetime of one run.
pub struct ServiceNetwork {
    service: reqwest::Url,
    proxy: PinnedSocksProxy,
    http: reqwest::Client,
    protocol: &'static str,
    git_home: Option<tempfile::TempDir>,
}

tokio::task_local! {
    static SERVICE: ServiceNetwork;
}

impl ServiceNetwork {
    pub async fn prepare(service: &str, mode: NetworkMode, deadline: Instant) -> Result<Self> {
        Self::prepare_transport(service, mode, deadline, true).await
    }

    pub(crate) async fn prepare_transport(
        service: &str,
        mode: NetworkMode,
        deadline: Instant,
        allow_git: bool,
    ) -> Result<Self> {
        let url = service_url(service)?;
        let protocol = match (url.scheme(), mode) {
            ("wss", _) => "https",
            ("ws", NetworkMode::Local) => "http",
            _ => {
                bail!("public services require TLS (wss/https); use --local for a loopback fixture")
            }
        };
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("service URL has no host"))?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let port = url
            .port_or_known_default()
            .ok_or_else(|| anyhow!("service URL has no port"))?;
        let addresses = resolve(host, port, mode, deadline).await?;
        let proxy = PinnedSocksProxy::start(host.to_owned(), port, addresses).await?;
        let http = http_builder()
            .https_only(protocol == "https")
            .proxy(reqwest::Proxy::all(format!(
                "socks5h://{}",
                proxy.address()
            ))?)
            .build()?;
        Ok(Self {
            service: url,
            proxy,
            http,
            protocol,
            git_home: if allow_git {
                Some(tempfile::tempdir()?)
            } else {
                None
            },
        })
    }

    /// Run fixture, spec and probe operations within this service's pinned
    /// network context. The CLI uses a fresh scope for each watch iteration.
    pub async fn run<F: Future>(self, operation: F) -> F::Output {
        SERVICE.scope(self, operation).await
    }
}

fn service_url(service: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(service).context("invalid service URL")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("service URL must omit credentials, query and fragment");
    }
    if !matches!(url.scheme(), "ws" | "wss") {
        bail!("expected a ws/wss service URL");
    }
    Ok(url)
}

fn http_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
}

pub(crate) fn http_client() -> reqwest::Client {
    SERVICE
        .try_with(|network| network.http.clone())
        // Standalone library fixtures are also used directly against TestRelay.
        .unwrap_or_else(|_| http_builder().build().expect("initialize HTTP client"))
}

/// Library fixtures can connect directly to a loopback literal. For the
/// conventional localhost name, retain the validated address set for SDK
/// reconnects as well. Remote targets require an explicit network scope.
pub(crate) async fn websocket_proxy(
    service: &str,
) -> Result<(Option<nostr_sdk::prelude::Proxy>, Option<PinnedSocksProxy>)> {
    let url = service_url(service)?;
    if let Ok(proxy) = SERVICE.try_with(|network| {
        if url != network.service {
            bail!("client URL differs from the selected service");
        }
        Ok(nostr_sdk::prelude::Proxy::all(network.proxy.address()))
    }) {
        return Ok((Some(proxy?), None));
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("service URL has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
    {
        return Ok((None, None));
    }
    if !host.eq_ignore_ascii_case("localhost") {
        bail!("wrap client construction and audit operations in ServiceNetwork::run for non-loopback services");
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("missing service port"))?;
    let addresses = resolve(
        host,
        port,
        NetworkMode::Local,
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    let pin = PinnedSocksProxy::start(host.to_owned(), port, addresses).await?;
    Ok((
        Some(nostr_sdk::prelude::Proxy::all(pin.address())),
        Some(pin),
    ))
}

pub(crate) fn configure_git(cmd: &mut Command) {
    let _ = SERVICE.try_with(|network| {
        let Some(git_home) = &network.git_home else {
            // A read-only probe has no Git subprocesses or filesystem fixtures.
            cmd.env("GIT_ALLOW_PROTOCOL", "");
            return;
        };
        // Keep libcurl, credential discovery and commands without an explicit
        // fixture cwd independent of the invoking user's checkout and home.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(git_home.path())
            .env("HOME", git_home.path())
            .env("XDG_CONFIG_HOME", git_home.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "GIT_CEILING_DIRECTORIES",
                git_home
                    .path()
                    .parent()
                    .expect("temp directory has a parent"),
            )
            .env("GIT_ALLOW_PROTOCOL", network.protocol)
            .env("GIT_TEMPLATE_DIR", "")
            .env_remove("SSH_ASKPASS")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
            ])
            .arg(format!("http.proxy=socks5h://{}", network.proxy.address()));
    });
}

async fn resolve(
    host: &str,
    port: u16,
    mode: NetworkMode,
    deadline: Instant,
) -> Result<Vec<SocketAddr>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("overall timeout before resolving {host}");
    }
    let literal = host.parse::<IpAddr>().ok();
    if mode == NetworkMode::Local && literal.is_none() && !host.eq_ignore_ascii_case("localhost") {
        bail!("--local requires localhost or a literal loopback address");
    }
    let addresses: Vec<_> = match literal {
        Some(ip) => vec![SocketAddr::new(ip, port)],
        None => tokio::time::timeout(
            remaining.min(Duration::from_secs(5)),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .context("timed out resolving service")??
        .collect(),
    };
    if addresses.is_empty() {
        bail!("{host} resolved to no addresses");
    }
    for address in &addresses {
        match mode {
            NetworkMode::Public if !is_public_ip(address.ip()) => bail!(
                "non-public service address {} (use --local for a loopback fixture)",
                address.ip()
            ),
            NetworkMode::Local if !address.ip().is_loopback() => {
                bail!("--local requires loopback addresses")
            }
            _ => {}
        }
    }
    Ok(addresses)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && matches!((b, c), (31, 196) | (52, 193) | (88, 99) | (175, 48)))
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }

    // Public relay targets must be in the currently allocated global-unicast
    // space (2000::/3) and outside every special-purpose range within it.
    // This intentionally fails closed for future allocations. Keep this list
    // aligned with the IANA IPv6 Special-Purpose Address Registry.
    const SPECIAL_PURPOSE: &[(u128, u8)] = &[
        (0x2001_0000_0000_0000_0000_0000_0000_0000, 23), // IETF protocols
        (0x2001_0db8_0000_0000_0000_0000_0000_0000, 32), // documentation
        (0x2002_0000_0000_0000_0000_0000_0000_0000, 16), // 6to4
        (0x2620_004f_8000_0000_0000_0000_0000_0000, 48), // AS112
        (0x3fff_0000_0000_0000_0000_0000_0000_0000, 20), // documentation
    ];

    ipv6_has_prefix(ip, 0x2000_0000_0000_0000_0000_0000_0000_0000, 3)
        && !SPECIAL_PURPOSE
            .iter()
            .any(|(network, prefix)| ipv6_has_prefix(ip, *network, *prefix))
}

fn ipv6_has_prefix(ip: Ipv6Addr, network: u128, prefix_len: u8) -> bool {
    let shift = 128 - u32::from(prefix_len);
    (u128::from(ip) >> shift) == (network >> shift)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hardening_rejects_private_and_special_addresses() {
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.1.1",
            "192.0.2.1",
            "192.31.196.1",
            "192.52.193.1",
            "192.88.99.2",
            "192.175.48.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "2001:db8::1",
            "64:ff9b::8.8.8.8",
            "64:ff9b:1::1",
            "100::1",
            "100:0:0:1::1",
            "2001::1",
            "2002:0808:0808::1",
            "2620:4f:8000::1",
            "3fff::1",
            "5f00::1",
            "4000::1",
            "::8.8.8.8",
        ] {
            assert!(
                !is_public_ip(address.parse().unwrap()),
                "{address} must be rejected"
            );
        }
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[tokio::test]
    async fn http_and_git_stay_on_the_selected_service() {
        use std::net::TcpListener;
        use std::thread;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = origin.local_addr().unwrap().port();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_url = format!("http://{}/other.git", other.local_addr().unwrap());
        other.set_nonblocking(true).unwrap();

        let network = ServiceNetwork::prepare(
            &format!("ws://localhost:{port}"),
            NetworkMode::Local,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        let location = other_url.clone();
        let server = thread::spawn(move || {
            origin.set_nonblocking(true).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let origin = tokio::net::TcpListener::from_std(origin).unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    for _ in 0..2 {
                        let (mut stream, _) = origin.accept().await.unwrap();
                        let mut request = [0; 4096];
                        assert!(stream.read(&mut request).await.unwrap() > 0);
                        let response = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        stream.write_all(response.as_bytes()).await.unwrap();
                    }
                }).await.unwrap();
            });
        });
        network
            .run(async {
                let origin = format!("http://localhost:{port}/repo.git");
                assert_eq!(
                    http_client().get(&origin).send().await.unwrap().status(),
                    reqwest::StatusCode::FOUND
                );
                assert!(http_client().get(&other_url).send().await.is_err());
                // Exercise the synchronous Git calls used by fixture helpers on a
                // current-thread runtime. A separate proxy worker services them.
                for target in [&origin, &other_url] {
                    let git = crate::git_output::run_bounded(
                        crate::git_command().args(["ls-remote", target]),
                        Duration::from_secs(5),
                        65536,
                    )
                    .unwrap();
                    assert!(!git.status.success());
                }
            })
            .await;
        server.join().unwrap();
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn library_clients_check_their_scope_before_connecting() {
        assert!(websocket_proxy("ws://127.0.0.1:7000").await.is_ok());
        let error = websocket_proxy("wss://service.example")
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("ServiceNetwork::run"));
        let network = ServiceNetwork::prepare(
            "ws://127.0.0.1:7000/a",
            NetworkMode::Local,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        network
            .run(async {
                assert!(websocket_proxy("ws://127.0.0.1:7000/a").await.is_ok());
                assert!(websocket_proxy("ws://127.0.0.1:7000/b").await.is_err());
                assert!(websocket_proxy("wss://127.0.0.1:7000/a").await.is_err());
            })
            .await;
    }

    #[tokio::test]
    async fn public_and_local_policies_reject_out_of_scope_targets() {
        for (mode, target) in [
            (NetworkMode::Public, "ws://8.8.8.8"),
            (NetworkMode::Public, "wss://127.0.0.1"),
            (NetworkMode::Public, "wss://[::1]"),
            (NetworkMode::Local, "ws://192.168.1.1"),
            (NetworkMode::Local, "wss://8.8.8.8"),
            (NetworkMode::Local, "ws://relay.example"),
            (NetworkMode::Local, "ws://user@localhost"),
            (NetworkMode::Local, "ws://localhost/?query"),
            (NetworkMode::Local, "ws://localhost/#fragment"),
        ] {
            assert!(
                ServiceNetwork::prepare(target, mode, Instant::now() + Duration::from_secs(5))
                    .await
                    .is_err(),
                "{target}"
            );
        }
        let network = ServiceNetwork::prepare_transport(
            "ws://127.0.0.1",
            NetworkMode::Local,
            Instant::now() + Duration::from_secs(5),
            false,
        )
        .await
        .unwrap();
        assert!(network.git_home.is_none());
        for target in ["ws://127.0.0.1", "ws://[::1]", "wss://localhost"] {
            ServiceNetwork::prepare(
                target,
                NetworkMode::Local,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        }
        assert!(
            resolve("example.com", 443, NetworkMode::Public, Instant::now())
                .await
                .unwrap_err()
                .to_string()
                .contains("overall timeout")
        );
    }
}
