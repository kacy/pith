// the rust (hyper 1.x + tokio + ring) counterpart of examples/gateway and
// bench/gateway.go, for bench/gateway_bench.sh. it does the same work on the
// same routes: strip the route prefix, pick an upstream round robin, skip one
// behind an open circuit breaker, retry a repeatable request on the next
// upstream, verify an ES256 bearer token against a JWKS document on /auth, and
// count each outcome. bodies are buffered so a retry can resend them.
//
//   cargo build --release --manifest-path bench/gateway_rust/Cargo.toml
//   TOKIO_WORKERS=16 ./bench/gateway_rust/target/release/gateway_rust <port> <jwks url> <upstream>...

use std::convert::Infallible;
use std::env;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderName, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, HOST};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use serde::Deserialize;
use tokio::net::TcpListener;

const BREAKER_FAILURES: i64 = 5;
const BREAKER_RESET: Duration = Duration::from_secs(10);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);

struct BreakerState {
    failures: i64,
    open: bool,
    opened_at: Instant,
    probing: bool,
}

struct Breaker {
    state: Mutex<BreakerState>,
}

impl Breaker {
    fn new() -> Self {
        Self {
            state: Mutex::new(BreakerState {
                failures: 0,
                open: false,
                opened_at: Instant::now(),
                probing: false,
            }),
        }
    }

    fn allow(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        if !s.open {
            return true;
        }
        if s.opened_at.elapsed() >= BREAKER_RESET && !s.probing {
            s.probing = true;
            return true;
        }
        false
    }

    fn success(&self) {
        let mut s = self.state.lock().unwrap();
        s.failures = 0;
        s.open = false;
        s.probing = false;
    }

    fn failure(&self) {
        let mut s = self.state.lock().unwrap();
        s.failures += 1;
        if s.probing || s.failures >= BREAKER_FAILURES {
            s.open = true;
            s.probing = false;
            s.opened_at = Instant::now();
        }
    }
}

struct Upstream {
    addr: String,
    br: Breaker,
    ok: AtomicI64,
    bad: AtomicI64,
}

struct Gateway {
    upstreams: Vec<Upstream>,
    next: AtomicI64,
    client: Client<HttpConnector, Full<Bytes>>,
    pub_key: UnparsedPublicKey<Vec<u8>>,
    issuer: String,
    audience: String,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    iss: String,
    aud: String,
    exp: i64,
}

#[derive(Deserialize)]
struct Jwk {
    x: String,
    y: String,
}

#[derive(Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn repeatable(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE
    )
}

fn text_response(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *resp.status_mut() = status;
    resp
}

impl Gateway {
    fn pick(&self, tried: &[bool]) -> Option<usize> {
        let n = self.upstreams.len();
        let start = (self.next.fetch_add(1, Ordering::Relaxed) + 1) as usize;
        for i in 0..n {
            let idx = (start + i) % n;
            if !tried[idx] && self.upstreams[idx].br.allow() {
                return Some(idx);
            }
        }
        None
    }

    fn verify(&self, token: &str) -> Result<String, ()> {
        let mut parts = token.split('.');
        let h = parts.next().ok_or(())?;
        let p = parts.next().ok_or(())?;
        let s = parts.next().ok_or(())?;
        if parts.next().is_some() {
            return Err(());
        }
        let sig = URL_SAFE_NO_PAD.decode(s).map_err(|_| ())?;
        if sig.len() != 64 {
            return Err(());
        }
        let mut signing_input = Vec::with_capacity(h.len() + 1 + p.len());
        signing_input.extend_from_slice(h.as_bytes());
        signing_input.push(b'.');
        signing_input.extend_from_slice(p.as_bytes());
        self.pub_key.verify(&signing_input, &sig).map_err(|_| ())?;

        let payload = URL_SAFE_NO_PAD.decode(p).map_err(|_| ())?;
        let claims: Claims = serde_json::from_slice(&payload).map_err(|_| ())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if claims.iss != self.issuer || claims.aud != self.audience || claims.exp <= now {
            return Err(());
        }
        Ok(claims.sub)
    }

    async fn forward(
        &self,
        req: Request<Incoming>,
        target: String,
        subject: Option<String>,
    ) -> Response<Full<Bytes>> {
        let (parts, body) = req.into_parts();
        let body_bytes = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return text_response(StatusCode::BAD_REQUEST, "bad request"),
        };

        let host = parts
            .headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let attempts = if repeatable(&parts.method) { 2 } else { 1 };
        let mut tried = vec![false; self.upstreams.len()];
        let mut status = StatusCode::SERVICE_UNAVAILABLE;
        let mut err_body = Bytes::from_static(b"no upstream available");

        for _ in 0..attempts {
            let Some(idx) = self.pick(&tried) else {
                break;
            };
            tried[idx] = true;
            let chosen = &self.upstreams[idx];

            let uri: Uri = match format!("http://{}{}", chosen.addr, target).parse() {
                Ok(u) => u,
                Err(_) => return text_response(StatusCode::BAD_REQUEST, "bad request"),
            };

            let mut out_builder = Request::builder().method(parts.method.clone()).uri(uri);
            let out_headers = out_builder.headers_mut().unwrap();
            for (name, val) in &parts.headers {
                let s = name.as_str();
                if !is_hop_by_hop(s)
                    && s != "x-auth-subject"
                    && !s.starts_with("x-forwarded-")
                    && name != HOST
                {
                    out_headers.append(name, val.clone());
                }
            }
            if let Ok(hv) = HeaderValue::from_str(&host) {
                out_headers.insert(HeaderName::from_static("x-forwarded-host"), hv);
            }
            out_headers.insert(
                HeaderName::from_static("x-forwarded-proto"),
                HeaderValue::from_static("http"),
            );
            if let Some(ref sub) = subject {
                if let Ok(hv) = HeaderValue::from_str(sub) {
                    out_headers.insert(HeaderName::from_static("x-auth-subject"), hv);
                }
            }

            let out_req = match out_builder.body(Full::new(body_bytes.clone())) {
                Ok(r) => r,
                Err(_) => return text_response(StatusCode::BAD_REQUEST, "bad request"),
            };

            let resp = match tokio::time::timeout(UPSTREAM_TIMEOUT, self.client.request(out_req))
                .await
            {
                Ok(Ok(r)) => r,
                _ => {
                    chosen.br.failure();
                    chosen.bad.fetch_add(1, Ordering::Relaxed);
                    status = StatusCode::BAD_GATEWAY;
                    err_body = Bytes::from_static(b"bad gateway");
                    continue;
                }
            };

            let resp_status = resp.status();
            let (resp_parts, resp_body) = resp.into_parts();
            let data = match tokio::time::timeout(UPSTREAM_TIMEOUT, resp_body.collect()).await {
                Ok(Ok(c)) => c.to_bytes(),
                _ => {
                    chosen.br.failure();
                    chosen.bad.fetch_add(1, Ordering::Relaxed);
                    status = StatusCode::BAD_GATEWAY;
                    err_body = Bytes::from_static(b"bad gateway");
                    continue;
                }
            };

            if matches!(
                resp_status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ) {
                chosen.br.failure();
                chosen.bad.fetch_add(1, Ordering::Relaxed);
                status = resp_status;
                err_body = data;
                continue;
            }

            chosen.br.success();
            chosen.ok.fetch_add(1, Ordering::Relaxed);

            let mut reply = Response::new(Full::new(data));
            *reply.status_mut() = resp_status;
            let reply_headers = reply.headers_mut();
            for (name, val) in &resp_parts.headers {
                if !is_hop_by_hop(name.as_str()) && name != CONTENT_LENGTH {
                    reply_headers.append(name, val.clone());
                }
            }
            return reply;
        }

        let mut reply = Response::new(Full::new(err_body));
        *reply.status_mut() = status;
        reply
    }

    async fn serve(&self, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        let raw_path = req.uri().path();
        if raw_path == "/healthz" {
            return Ok(text_response(StatusCode::OK, "ok"));
        }

        let mut path = raw_path.to_string();
        let mut subject = None;
        if path == "/auth" || path.starts_with("/auth/") {
            let auth = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let Some(token) = auth.strip_prefix("Bearer ") else {
                return Ok(text_response(StatusCode::UNAUTHORIZED, "unauthorized"));
            };
            match self.verify(token) {
                Ok(sub) => subject = Some(sub),
                Err(_) => return Ok(text_response(StatusCode::UNAUTHORIZED, "unauthorized")),
            }
            let stripped = path.strip_prefix("/auth").unwrap_or("");
            path = if stripped.is_empty() {
                "/".to_string()
            } else {
                stripped.to_string()
            };
        }

        let target = match req.uri().query() {
            Some(q) if !q.is_empty() => format!("{path}?{q}"),
            _ => path,
        };
        Ok(self.forward(req, target, subject).await)
    }
}

fn pad32(mut v: Vec<u8>) -> Result<[u8; 32], String> {
    if v.len() > 32 {
        return Err("coordinate > 32 bytes".to_string());
    }
    let mut out = [0u8; 32];
    let offset = 32 - v.len();
    out[offset..].copy_from_slice(&v);
    v.clear();
    Ok(out)
}

async fn fetch_key(
    client: &Client<HttpConnector, Full<Bytes>>,
    url: &str,
) -> Result<UnparsedPublicKey<Vec<u8>>, String> {
    let uri: Uri = url.parse().map_err(|e| format!("bad jwks url: {e}"))?;
    let resp = client
        .get(uri)
        .await
        .map_err(|e| format!("fetch jwks: {e}"))?;
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("read jwks: {e}"))?
        .to_bytes();
    let set: JwkSet = serde_json::from_slice(&bytes).map_err(|e| format!("parse jwks: {e}"))?;
    let first = set.keys.first().ok_or_else(|| "empty key set".to_string())?;
    let x = pad32(
        URL_SAFE_NO_PAD
            .decode(&first.x)
            .map_err(|e| format!("decode x: {e}"))?,
    )?;
    let y = pad32(
        URL_SAFE_NO_PAD
            .decode(&first.y)
            .map_err(|e| format!("decode y: {e}"))?,
    )?;
    let mut sec1 = Vec::with_capacity(65);
    sec1.push(0x04);
    sec1.extend_from_slice(&x);
    sec1.extend_from_slice(&y);
    Ok(UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, sec1))
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: gateway_rust <port> <jwks url> <upstream>...");
        std::process::exit(2);
    }
    let port = args[1].clone();
    let jwks_url = args[2].clone();
    let upstream_addrs = args[3..].to_vec();

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = env::var("TOKIO_WORKERS").ok().and_then(|v| v.parse().ok()) {
        builder.worker_threads(n);
    }
    let rt = builder.enable_all().build().expect("tokio runtime");

    rt.block_on(async move {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(1)));

        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(256)
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);

        let pub_key = match fetch_key(&client, &jwks_url).await {
            Ok(k) => k,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };

        let upstreams = upstream_addrs
            .into_iter()
            .map(|addr| Upstream {
                addr,
                br: Breaker::new(),
                ok: AtomicI64::new(0),
                bad: AtomicI64::new(0),
            })
            .collect();

        let gw = Arc::new(Gateway {
            upstreams,
            next: AtomicI64::new(0),
            client,
            pub_key,
            issuer: "example-idp".to_string(),
            audience: "gateway".to_string(),
        });

        let ln = match TcpListener::bind(format!("0.0.0.0:{port}")).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };

        loop {
            let Ok((conn, _)) = ln.accept().await else {
                continue;
            };
            let _ = conn.set_nodelay(true);
            let gw = Arc::clone(&gw);
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let gw = Arc::clone(&gw);
                    async move { gw.serve(req).await }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
}
