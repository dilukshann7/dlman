//! Keeps web pages away from the local API.
//!
//! Any page can send requests to localhost, and one that points its own domain
//! there (DNS rebinding) can even read the answers.

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

/// Match a complete extension origin, not a prefix that also accepts paths,
/// credentials, suffixes or an opaque/null web origin.
pub fn extension_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else { return false };
    let host = origin.strip_prefix("chrome-extension://").or_else(|| origin.strip_prefix("moz-extension://"));
    host.is_some_and(|host| {
        !host.is_empty() && host.len() <= 128 && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// Extensions may omit the Origin of simple requests; pages cannot.
pub fn allowed_origin(headers: &HeaderMap) -> bool {
    headers.get_all(header::ORIGIN).iter().all(extension_origin)
}

fn local_host(host: Option<&str>, port: u16) -> bool {
    host.and_then(|host| host.strip_suffix(&format!(":{port}")))
        .is_some_and(|name| name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")
}

pub async fn guard(State(port): State<u16>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|value| value.to_str().ok());
    if !local_host(host, port) || !allowed_origin(request.headers()) {
        return (StatusCode::FORBIDDEN, "Use the DLMan browser extension.").into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::super::{cors, CorsLayer};
    use axum::{routing::{get, post}, Router};
    use reqwest::{header, Client, Method, StatusCode};

    const CHROME: &str = "chrome-extension://abcdefghijklmnop";
    const FIREFOX: &str = "moz-extension://0c1d2e3f-aaaa-bbbb-cccc-1234567890ab";

    async fn server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cors: CorsLayer = cors();
        let app = Router::new()
            .route("/api/downloads", get(|| async { "list" }))
            .route("/api/show-dialog", post(|| async { "shown" }))
            .route("/ws", get(|| async { "socket" }))
            .layer(cors)
            .layer(axum::middleware::from_fn_with_state(port, super::guard));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("127.0.0.1:{port}")
    }

    fn client() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn web_pages_cannot_use_any_endpoint() {
        let address = server().await;
        let client = client();
        for origin in ["https://evil.example", "null", "http://127.0.0.1:1", "chrome-extension://", "chrome-extension://abc.evil.example/x"] {
            for (method, path) in [(Method::GET, "/api/downloads"), (Method::POST, "/api/show-dialog"), (Method::GET, "/ws"), (Method::OPTIONS, "/api/show-dialog")] {
                let response = client.request(method, format!("http://{address}{path}"))
                    .header(header::ORIGIN, origin).send().await.unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin} {path}");
                assert!(response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
            }
        }
    }

    #[tokio::test]
    async fn rebound_domains_are_refused_without_an_origin() {
        let address = server().await;
        let port = address.rsplit(':').next().unwrap().to_owned();
        let status = |host: String| {
            let request = client().get(format!("http://{address}/api/downloads")).header(header::HOST, host);
            async move { request.send().await.unwrap().status() }
        };
        assert_eq!(status(format!("evil.example:{port}")).await, StatusCode::FORBIDDEN);
        assert_eq!(status("127.0.0.1:1".into()).await, StatusCode::FORBIDDEN);
        assert_eq!(status(format!("127.0.0.1.evil.example:{port}")).await, StatusCode::FORBIDDEN);
        assert_eq!(status(format!("localhost:{port}")).await, StatusCode::OK);
        assert_eq!(status(format!("127.0.0.1:{port}")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn extensions_keep_full_access() {
        let address = server().await;
        let client = client();
        for origin in [CHROME, FIREFOX] {
            let response = client.post(format!("http://{address}/api/show-dialog"))
                .header(header::ORIGIN, origin).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
            let preflight = client.request(Method::OPTIONS, format!("http://{address}/api/show-dialog"))
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                .send().await.unwrap();
            assert_eq!(preflight.status(), StatusCode::OK);
            assert_eq!(preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        }
        let response = client.get(format!("http://{address}/api/downloads")).send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "list");
    }
}
