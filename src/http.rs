//! The one exposed HTTP server.
//!
//!   GET /healthz          -> ok                          (open)
//!   GET /metrics          -> Prometheus text format      (open: scrapers can't sign)
//!   GET /file?path=...    -> a note's bytes (absolute path or search-hit path)
//!   everything else       -> the engine (/mcp, /query, /search, /health)
//!
//! Every request except the two open ones passes the auth layer first; one
//! that gets in without a signature must also name an accepted Host. The layer
//! also decides which collections the request may see (`Access`, in its
//! extensions).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};

use crate::access::Access;
use crate::auth::{self, AuthState, Rejection, Sender};
use crate::files::handle_file;
use crate::host::AllowedHosts;
use crate::metrics::{metric_add, metrics_render, normalize_path_label, unix_now};
use crate::scope::Collections;

/// Largest request body the auth layer buffers to check its signature.
const MAX_SIGNED_BODY: usize = 16 * 1024 * 1024;

const HOST_REFUSED: Rejection = (
    403,
    "host not allowed without a signature: add it to [http] allowed_hosts in the server's config.toml",
);

pub struct AppState {
    pub collections: Collections,
    pub auth: Option<Arc<AuthState>>,
    /// Host names accepted from callers that don't sign.
    pub hosts: AllowedHosts,
}

pub fn router(state: Arc<AppState>, engine: Router) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .route("/file", get(file))
        .with_state(Arc::clone(&state))
        .fallback_service(engine)
        .layer(middleware::from_fn_with_state(state, auth_layer))
        .layer(middleware::from_fn(count_requests))
}

async fn metrics() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics_render(),
    )
        .into_response()
}

async fn file(
    State(st): State<Arc<AppState>>,
    Extension(access): Extension<Access>,
    req: Request,
) -> Response {
    handle_file(req.uri().query(), &st.collections, &access)
}

async fn auth_layer(
    State(st): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if path == "/healthz" || path == "/metrics" {
        return next.run(req).await;
    }
    // IPv4 clients of a dual-stack socket arrive as ::ffff:a.b.c.d.
    let src = peer.ip().to_canonical().to_string();
    let sender = match st.auth.as_deref() {
        Some(auth) => match auth::precheck(auth, &src, req.headers(), unix_now()) {
            Ok(sender) => sender,
            Err(e) => return reject(e, req.method(), req.uri(), &src),
        },
        None => Sender::Unsigned(Access::All),
    };
    // No page in a browser can sign, so a signature settles the Host as well.
    if matches!(sender, Sender::Unsigned(_)) && !st.hosts.accept(req.uri(), req.headers()) {
        return reject(HOST_REFUSED, req.method(), req.uri(), &src);
    }
    let access = match sender {
        Sender::Unsigned(access) => access,
        Sender::Signed(claim) => {
            // The signature covers the body: buffer it, check, then pass it on.
            let (parts, body) = req.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, MAX_SIGNED_BODY).await else {
                return (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response();
            };
            let url = target(&parts.uri);
            let access = match claim.verify(parts.method.as_str(), url, &bytes, unix_now()) {
                Ok(access) => access,
                Err(e) => return reject(e, &parts.method, &parts.uri, &src),
            };
            req = Request::from_parts(parts, Body::from(bytes));
            access
        }
    };
    req.extensions_mut().insert(access);
    next.run(req).await
}

/// The request target as sent: path plus `?query`.
fn target(uri: &Uri) -> &str {
    uri.path_and_query().map(|p| p.as_str()).unwrap_or("/")
}

fn reject((code, msg): Rejection, method: &Method, uri: &Uri, src: &str) -> Response {
    metric_add(
        "mademind_auth_rejections_total",
        &[("code", code.to_string().as_str())],
        1.0,
    );
    let url = target(uri);
    eprintln!("mademind: auth reject {method} {url} from {src}: {msg}");
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::UNAUTHORIZED);
    (status, msg).into_response()
}

async fn count_requests(req: Request, next: Next) -> Response {
    let path = normalize_path_label(req.uri().path());
    let resp = next.run(req).await;
    metric_add(
        "mademind_http_requests_total",
        &[("path", path), ("code", resp.status().as_str())],
        1.0,
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::tests::{auth_state_for, signed_headers, test_keypair};
    use crate::auth::{HDR_CLIENT, HDR_SIGNATURE, HDR_TIMESTAMP};
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::Request as HttpRequest;
    use axum::routing::any;
    use std::fs;
    use std::path::PathBuf;
    use tower::ServiceExt;

    /// The app with an echo "engine" that reports what reached it.
    fn app(roots: Vec<PathBuf>, auth: Option<Arc<AuthState>>) -> Router {
        let collections = roots
            .into_iter()
            .enumerate()
            .map(|(i, p)| (format!("c{i}"), crate::scope::tests::markdown(&p)))
            .collect();
        let engine = Router::new().fallback(any(|req: Request| async move {
            let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                .await
                .unwrap();
            format!("engine:{}", String::from_utf8_lossy(&body))
        }));
        let hosts = AllowedHosts::default();
        router(
            Arc::new(AppState {
                collections,
                auth,
                hosts,
            }),
            engine,
        )
        .layer(MockConnectInfo(SocketAddr::from(([192, 168, 1, 9], 5555))))
    }

    async fn call(app: Router, req: HttpRequest<Body>) -> (u16, String) {
        let r = app.oneshot(req).await.unwrap();
        let s = r.status().as_u16();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (s, String::from_utf8_lossy(&b).into_owned())
    }

    fn get(uri: &str) -> HttpRequest<Body> {
        HttpRequest::get(uri).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn healthz_metrics_and_engine_fallback() {
        let a = app(vec![], None);
        assert_eq!(call(a.clone(), get("/healthz")).await, (200, "ok".into()));
        let (s, b) = call(a.clone(), get("/metrics")).await;
        assert_eq!(s, 200);
        assert!(b.contains("# TYPE mademind_http_requests_total counter"));
        // the earlier /healthz call was counted
        assert!(b.contains("mademind_http_requests_total{code=\"200\",path=\"/healthz\"}"));
        let r = HttpRequest::post("/mcp").body(Body::from("hi")).unwrap();
        assert_eq!(call(a, r).await, (200, "engine:hi".into()));
    }

    #[tokio::test]
    async fn file_endpoint() {
        let d = std::env::temp_dir().join(format!("mademind-http-file-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.md"), "alpha").unwrap();
        let a = app(vec![d.clone()], None);
        let dp = d.to_string_lossy();
        assert_eq!(
            call(a.clone(), get(&format!("/file?path={dp}/a.md"))).await,
            (200, "alpha".into())
        );
        assert_eq!(
            call(a.clone(), get(&format!("/file?path={dp}/../etc/passwd")))
                .await
                .0,
            403
        );
        assert_eq!(call(a.clone(), get("/file?path=/etc/passwd")).await.0, 403);
        assert_eq!(
            call(a.clone(), get(&format!("/file?path={dp}/nope.md")))
                .await
                .0,
            404
        );
        assert_eq!(call(a, get("/file")).await.0, 400);
        let _ = fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn auth_enforces_and_passes_body_through() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = app(vec![], Some(Arc::new(auth_state_for(vk, "laptop", 300))));

        // open endpoints
        assert_eq!(call(a.clone(), get("/healthz")).await.0, 200);
        assert_eq!(call(a.clone(), get("/metrics")).await.0, 200);
        // unsigned / badly signed -> 401
        assert_eq!(call(a.clone(), get("/query")).await.0, 401);
        let bad = HttpRequest::get("/query")
            .header(HDR_CLIENT, "laptop")
            .header(HDR_TIMESTAMP, unix_now().to_string())
            .header(HDR_SIGNATURE, "AAAA")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(a.clone(), bad).await.0, 401);

        // signed POST with a query string: reaches the engine with its body
        let body = b"{\"searches\":[]}";
        let (c, t, s) = signed_headers(&sk, "laptop", unix_now(), "POST", "/query?x=1", body);
        let ok = HttpRequest::post("/query?x=1")
            .header(HDR_CLIENT, c)
            .header(HDR_TIMESTAMP, t)
            .header(HDR_SIGNATURE, s)
            .body(Body::from(&body[..]))
            .unwrap();
        assert_eq!(call(a, ok).await, (200, "engine:{\"searches\":[]}".into()));
    }

    /// What can be refused from the headers is, without reading the body (an
    /// oversized one would otherwise answer 413).
    #[tokio::test]
    async fn hopeless_requests_are_refused_before_the_body() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = app(vec![], Some(Arc::new(auth_state_for(vk, "laptop", 300))));
        let big = || Body::from(vec![b' '; MAX_SIGNED_BODY + 1]);
        let send = |client: &str, ts: i64, sig: &str| {
            HttpRequest::post("/query")
                .header(HDR_CLIENT, client)
                .header(HDR_TIMESTAMP, ts.to_string())
                .header(HDR_SIGNATURE, sig)
                .body(big())
                .unwrap()
        };
        let now = unix_now();
        let (_, _, sig) = signed_headers(&sk, "laptop", now, "POST", "/query", b"");
        let unsigned = HttpRequest::post("/query").body(big()).unwrap();
        assert_eq!(call(a.clone(), unsigned).await.0, 401);
        assert_eq!(call(a.clone(), send("other", now, &sig)).await.0, 401);
        let (code, msg) = call(a.clone(), send("laptop", now - 1000, &sig)).await;
        assert_eq!((code, msg.as_str()), (401, "bad or expired timestamp"));
        assert_eq!(call(a.clone(), send("laptop", now, "AAAA")).await.0, 401);
        // a plausible signature has to be checked against the body
        assert_eq!(call(a, send("laptop", now, &sig)).await.0, 413);
    }

    /// DNS rebinding: a web page's own domain, pointed at this machine.
    #[tokio::test]
    async fn unsigned_requests_need_an_accepted_host() {
        let req = |uri: &str, host: &str| {
            HttpRequest::get(uri)
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let (sk, vk, _) = test_keypair("laptop");
        let mut open = auth_state_for(vk, "laptop", 300);
        open.open_to_all();
        for auth in [None, Some(Arc::new(open))] {
            let signs = auth.is_some();
            let a = app(vec![], auth);
            let (code, msg) = call(a.clone(), req("/query", "evil.example:8888")).await;
            assert_eq!(code, 403);
            assert!(msg.contains("allowed_hosts"), "{msg}");
            assert_eq!(call(a.clone(), req("/file?path=x", "evil")).await.0, 403);
            assert_eq!(
                call(a.clone(), req("/query", "localhost:8888")).await.0,
                200
            );
            assert_eq!(
                call(a.clone(), req("/healthz", "evil.example")).await.0,
                200
            );
            assert_eq!(
                call(a.clone(), req("/metrics", "evil.example")).await.0,
                200
            );
            let mut r = req("/query", "notes.lan");
            let (c, t, s) = signed_headers(&sk, "laptop", unix_now(), "GET", "/query", b"");
            for (k, v) in [(HDR_CLIENT, c), (HDR_TIMESTAMP, t), (HDR_SIGNATURE, s)] {
                r.headers_mut().insert(k, v.parse().unwrap());
            }
            assert_eq!(call(a, r).await.0, if signs { 200 } else { 403 });
        }
    }

    #[tokio::test]
    async fn signed_requests_may_use_any_host() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = app(vec![], Some(Arc::new(auth_state_for(vk, "laptop", 300))));
        let (c, t, s) = signed_headers(&sk, "laptop", unix_now(), "GET", "/query", b"");
        let r = HttpRequest::get("/query")
            .header(header::HOST, "notes.example")
            .header(HDR_CLIENT, c)
            .header(HDR_TIMESTAMP, t)
            .header(HDR_SIGNATURE, s)
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(a, r).await.0, 200);
    }
}
