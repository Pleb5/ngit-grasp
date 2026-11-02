//! Fixed-destination Blossom forwarding. The backend owns authorization and
//! storage; this layer never signs, rewrites tokens, or follows redirects.
use std::{io, sync::Arc, time::Duration};

use futures_util::{stream, StreamExt};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::{
    body::{Body, Frame, Incoming},
    header::{HeaderMap, HeaderName, HeaderValue},
    Method, Request, Response, StatusCode,
};
use nostr_sdk::prelude::Url;
use tokio::sync::{mpsc, Semaphore};

use crate::{
    config::Config,
    git::{empty_body, full_body, GitResponseBody},
};

pub(super) struct BlossomProxy {
    backend: Url,
    public_authority: HeaderValue,
    client: reqwest::Client,
    permits: Arc<Semaphore>,
    max_body: usize,
    timeout: Duration,
}

pub(super) fn is_blossom_path(path: &str) -> bool {
    if matches!(path, "/upload" | "/mirror" | "/media" | "/report") {
        return true;
    }
    if let Some(key) = path.strip_prefix("/list/") {
        return hex64(key);
    }
    let Some(name) = path.strip_prefix('/') else {
        return false;
    };
    let Some((hash, suffix)) = name.split_at_checked(64) else {
        return false;
    };
    hex64(hash) && (suffix.is_empty() || suffix.starts_with('.') && !suffix.contains('/'))
}

fn hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn allowed(method: &Method, path: &str) -> bool {
    if method == Method::OPTIONS {
        return true;
    }
    match path {
        "/upload" | "/media" => matches!(*method, Method::PUT | Method::HEAD),
        "/mirror" | "/report" => *method == Method::PUT,
        p if p.starts_with("/list/") => *method == Method::GET,
        _ => matches!(*method, Method::GET | Method::HEAD | Method::DELETE),
    }
}

/// RFC 9110 connection-specific fields must not cross either proxy hop.
fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|s| HeaderName::from_bytes(s.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
    ] {
        headers.remove(name);
    }
}

fn cors(headers: &mut HeaderMap) {
    headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    headers.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, HEAD, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        HeaderValue::from_static(
            "Authorization, Content-Type, Range, X-SHA-256, X-Content-Length, X-Content-Type, *",
        ),
    );
    headers.insert(
        "access-control-expose-headers",
        HeaderValue::from_static(
            "X-Reason, Content-Length, Content-Range, Content-Encoding, ETag, Location, Sunset",
        ),
    );
}

fn error(status: StatusCode, reason: &'static str) -> Response<GitResponseBody> {
    let mut response = Response::builder()
        .status(status)
        .header("x-reason", reason)
        .body(full_body(reason))
        .unwrap();
    cors(response.headers_mut());
    response
}

impl BlossomProxy {
    pub(super) fn from_config(config: &Config) -> anyhow::Result<Option<Self>> {
        let Some(backend) = config.blossom_proxy_url.clone() else {
            return Ok(None);
        };
        let public = config.blossom_public_origin()?;
        let authority = public
            .as_str()
            .split_once("://")
            .unwrap()
            .1
            .trim_end_matches('/');
        let timeout = Duration::from_secs(config.blossom_proxy_timeout_secs);
        Ok(Some(Self {
            backend,
            public_authority: HeaderValue::from_str(authority)?,
            client: reqwest::Client::builder()
                .no_proxy()
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(timeout)
                .build()?,
            permits: Arc::new(Semaphore::new(config.blossom_proxy_concurrency)),
            max_body: config.blossom_proxy_max_body_bytes as usize,
            timeout,
        }))
    }

    pub(super) async fn forward(&self, req: Request<Incoming>) -> Response<GitResponseBody> {
        if !allowed(req.method(), req.uri().path()) {
            return error(StatusCode::METHOD_NOT_ALLOWED, "Unsupported Blossom method");
        }
        if req.method() == Method::OPTIONS {
            let mut response = Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(empty_body())
                .unwrap();
            cors(response.headers_mut());
            return response;
        }
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Blossom forwarding is busy",
            );
        };
        if req
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > self.max_body as u64)
        {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Blossom request body exceeds forwarding limit",
            );
        }
        let deadline = tokio::time::Instant::now() + self.timeout;
        let (parts, body) = req.into_parts();
        let empty = body.size_hint().exact() == Some(0);
        let mut url = self.backend.clone();
        url.set_path(parts.uri.path());
        url.set_query(parts.uri.query());
        let mut headers = parts.headers;
        strip_hop_headers(&mut headers);
        // Public identity comes only from configuration. Untrusted forwarding
        // headers cannot alter backend authorization or bypass its IP policy.
        let untrusted: Vec<_> = headers
            .keys()
            .filter(|n| {
                n.as_str() == "forwarded"
                    || n.as_str().starts_with("x-forwarded-")
                    || n.as_str() == "x-real-ip"
            })
            .cloned()
            .collect();
        for name in untrusted {
            headers.remove(name);
        }
        headers.insert("host", self.public_authority.clone());
        headers.remove("expect");
        if empty {
            // Turning a known-empty Incoming into an unknown-length stream
            // loses the zero Content-Length required by bodyless ownership claims.
            headers.insert("content-length", HeaderValue::from_static("0"));
        }
        let too_large = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = too_large.clone();
        let stream = Limited::new(body, self.max_body)
            .into_data_stream()
            .map(move |result| {
                if let Err(error) = &result {
                    if error.is::<http_body_util::LengthLimitError>() {
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                result
            });
        let body = if empty {
            reqwest::Body::from(Vec::new())
        } else {
            reqwest::Body::wrap_stream(stream)
        };
        let result = self
            .client
            .request(parts.method, url)
            .headers(headers)
            .body(body)
            .send()
            .await;
        let upstream = match result {
            Ok(response) => response,
            Err(_) if too_large.load(std::sync::atomic::Ordering::Relaxed) => {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Blossom request body exceeds forwarding limit",
                );
            }
            Err(e) => {
                // Do not expose backend addresses, credentials or error bodies.
                return error(
                    if e.is_timeout() {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    },
                    "Blossom backend request failed",
                );
            }
        };
        let status = upstream.status();
        let mut headers = upstream.headers().clone();
        strip_hop_headers(&mut headers);
        cors(&mut headers);
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            // Keep the concurrency slot until the downstream finishes, errors,
            // times out, or drops its body. A slow reader cannot pin it forever.
            let _permit = permit;
            let mut body = upstream.bytes_stream();
            loop {
                let next = tokio::select! {
                    _ = tx.closed() => break,
                    result = tokio::time::timeout_at(deadline, body.next()) => result,
                };
                let item = match next {
                    Ok(Some(Ok(bytes))) => Ok(Frame::data(bytes)),
                    Ok(Some(Err(e))) => Err(io::Error::other(e)),
                    Ok(None) => break,
                    Err(_) => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Blossom response deadline",
                    )),
                };
                let failed = item.is_err();
                if !matches!(
                    tokio::time::timeout_at(deadline, tx.send(item)).await,
                    Ok(Ok(()))
                ) || failed
                {
                    break;
                }
            }
        });
        let stream = stream::unfold((rx, false), move |(mut rx, done)| async move {
            if done {
                return None;
            }
            if tokio::time::Instant::now() >= deadline {
                return Some((
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Blossom response deadline",
                    )),
                    (rx, true),
                ));
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(item)) => Some((item, (rx, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Blossom response deadline",
                    )),
                    (rx, true),
                )),
            }
        });
        let mut response = Response::new(BodyExt::boxed(StreamBody::new(stream)));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::{
        convert::Infallible,
        future::Future,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::{net::TcpListener, task::JoinHandle};

    struct Server {
        url: String,
        task: JoinHandle<()>,
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn server<F, Fut>(handler: F) -> Server
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<GitResponseBody>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let handler = handler.clone();
                        connections.spawn(async move {
                            let _ = http1::Builder::new().serve_connection(TokioIo::new(socket), service_fn(move |req| {
                                let handler = handler.clone();
                                async move { Ok::<_, Infallible>(handler(req).await) }
                            })).await;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Server { url, task }
    }

    async fn proxy(backend: &Server, max_body: u64, concurrency: usize, timeout: u64) -> Server {
        let mut config = Config::for_testing();
        config.domain = "relay.example".into();
        config.blossom_proxy_url = Some(backend.url.parse().unwrap());
        config.blossom_proxy_max_body_bytes = max_body;
        config.blossom_proxy_concurrency = concurrency;
        config.blossom_proxy_timeout_secs = timeout;
        let proxy = Arc::new(BlossomProxy::from_config(&config).unwrap().unwrap());
        server(move |req| {
            let proxy = proxy.clone();
            async move { proxy.forward(req).await }
        })
        .await
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[test]
    fn only_reserved_root_paths_match() {
        for path in [
            "/upload".to_string(),
            "/mirror".into(),
            "/media".into(),
            "/report".into(),
            format!("/list/{}", "a".repeat(64)),
            format!("/{}.tar.gz", "b".repeat(64)),
        ] {
            assert!(is_blossom_path(&path), "{path}");
        }
        for path in [
            "/",
            "/icon.png",
            "/.well-known/nostr.json",
            "/metrics",
            "/npub1/repo.git/info/refs",
            "/upload/extra",
            "/list/not-a-key",
            "/%75pload",
            "//upload",
            "/prs/upload",
        ] {
            assert!(!is_blossom_path(path), "{path}");
        }
        assert!(!is_blossom_path(&format!(
            "/{}.git/info/refs",
            "a".repeat(64)
        )));
    }

    #[tokio::test]
    async fn forwards_exact_body_auth_range_query_and_status_without_proxy_headers() {
        let backend = server(|req| async move {
            assert_eq!(req.method(), Method::PUT);
            assert_eq!(
                req.uri().path_and_query().unwrap().as_str(),
                "/upload?test=1"
            );
            assert_eq!(
                req.headers()["authorization"],
                "Nostr signed-token-is-opaque"
            );
            assert_eq!(req.headers()["host"], "relay.example");
            assert_eq!(req.headers()["range"], "bytes=1-2");
            assert!(!req.headers().contains_key("x-hop"));
            assert!(!req.headers().contains_key("forwarded"));
            assert!(!req.headers().contains_key("x-forwarded-host"));
            assert!(!req.headers().contains_key("x-real-ip"));
            assert_eq!(
                req.collect().await.unwrap().to_bytes(),
                "exact request bytes"
            );
            Response::builder()
                .status(206)
                .header("connection", "x-hidden")
                .header("x-hidden", "removed")
                .header("content-range", "bytes 1-2/3")
                .header("etag", "unchanged")
                .header("content-encoding", "gzip")
                .header("x-reason", "backend reason")
                .body(full_body("raw encoded bytes"))
                .unwrap()
        })
        .await;
        let proxy = proxy(&backend, 1024, 2, 5).await;
        let response = client()
            .put(format!("{}upload?test=1", proxy.url))
            .header("authorization", "Nostr signed-token-is-opaque")
            .header("range", "bytes=1-2")
            .header("connection", "x-hop")
            .header("x-hop", "secret")
            .header("forwarded", "host=evil")
            .header("x-forwarded-host", "evil")
            .header("x-real-ip", "1.2.3.4")
            .body("exact request bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 206);
        assert!(!response.headers().contains_key("x-hidden"));
        assert_eq!(response.headers()["content-range"], "bytes 1-2/3");
        assert_eq!(response.headers()["content-encoding"], "gzip");
        assert_eq!(response.headers()["etag"], "unchanged");
        assert_eq!(response.headers()["x-reason"], "backend reason");
        assert_eq!(response.bytes().await.unwrap(), "raw encoded bytes");
    }

    #[tokio::test]
    async fn upload_streams_before_eof_and_limits_fixed_and_chunked_bodies() {
        let first_chunk = Arc::new(tokio::sync::Notify::new());
        let seen = first_chunk.clone();
        let backend = server(move |mut req| {
            let seen = seen.clone();
            async move {
                let frame = req.frame().await.unwrap().unwrap();
                assert!(!frame.into_data().unwrap().is_empty());
                seen.notify_one();
                match req.collect().await {
                    Ok(_) => Response::new(full_body("done")),
                    Err(_) => Response::new(empty_body()),
                }
            }
        })
        .await;
        let proxy = proxy(&backend, 8, 2, 5).await;
        let (tx, rx) = mpsc::channel::<Result<hyper::body::Bytes, io::Error>>(1);
        let body = reqwest::Body::wrap_stream(stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|x| (x, rx))
        }));
        let request = client().put(format!("{}upload", proxy.url)).body(body);
        let task = tokio::spawn(async move { request.send().await.unwrap() });
        tx.send(Ok("1234".into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), first_chunk.notified())
            .await
            .expect("backend receives first chunk before upload EOF");
        tx.send(Ok("56789".into())).await.unwrap();
        drop(tx);
        assert_eq!(task.await.unwrap().status(), 413);
        let response = client()
            .put(format!("{}upload", proxy.url))
            .body("123456789")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
    }

    #[tokio::test]
    async fn redirects_are_returned_without_sending_authorization_to_the_destination() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let sink = server(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Response::new(empty_body()) }
        })
        .await;
        let target = sink.url.clone();
        let backend = server(move |_| {
            let target = target.clone();
            async move {
                Response::builder()
                    .status(307)
                    .header("location", target)
                    .body(empty_body())
                    .unwrap()
            }
        })
        .await;
        let proxy = proxy(&backend, 1024, 1, 5).await;
        let response = client()
            .put(format!("{}upload", proxy.url))
            .header("authorization", "Nostr token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 307);
        assert_eq!(response.headers()["location"], sink.url);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn busy_and_timed_out_backend_do_not_hold_unbounded_requests() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let backend = server(move |_| {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                std::future::pending::<Response<GitResponseBody>>().await
            }
        })
        .await;
        let proxy = proxy(&backend, 1024, 1, 1).await;
        let request = client().put(format!("{}upload", proxy.url));
        let first = tokio::spawn(async move { request.send().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let second = client()
            .put(format!("{}upload", proxy.url))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 503);
        assert_eq!(first.await.unwrap().status(), 504);
        // A new request gets a slot after the timeout (and times out itself).
        assert_eq!(
            client()
                .put(format!("{}upload", proxy.url))
                .send()
                .await
                .unwrap()
                .status(),
            504
        );
    }
    #[tokio::test]
    async fn response_stream_holds_a_slot_until_cancelled_and_then_releases_it() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let backend = server(move |_| {
            let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    let stream = stream::once(async {
                        Ok::<_, io::Error>(Frame::data("first chunk".into()))
                    })
                    .chain(stream::pending());
                    Response::new(BodyExt::boxed(StreamBody::new(stream)))
                } else {
                    Response::new(full_body("next response"))
                }
            }
        })
        .await;
        let proxy = proxy(&backend, 1024, 1, 5).await;
        let http = client();
        let path = format!("{}{}", proxy.url, "a".repeat(64));
        let mut first = http.get(&path).send().await.unwrap().bytes_stream();
        assert_eq!(first.next().await.unwrap().unwrap(), "first chunk");
        assert_eq!(http.get(&path).send().await.unwrap().status(), 503);
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let next = http.get(&path).send().await.unwrap();
                if next.status() == StatusCode::OK {
                    assert_eq!(next.text().await.unwrap(), "next response");
                    break;
                }
                assert_eq!(next.status(), 503);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled response releases its slot promptly");
    }

    #[tokio::test]
    async fn response_deadline_aborts_a_partial_body_instead_of_completing_it() {
        let backend = server(|_| async {
            let stream = stream::once(async { Ok::<_, io::Error>(Frame::data("partial".into())) })
                .chain(stream::pending());
            Response::new(BodyExt::boxed(StreamBody::new(stream)))
        })
        .await;
        let proxy = proxy(&backend, 1024, 1, 1).await;
        let response = client()
            .get(format!("{}{}", proxy.url, "a".repeat(64)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.bytes().await.is_err());
    }
}
