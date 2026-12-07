//! Axum HTTP router: MCP (`/mcp`), REST tool API (`/api/v1/call/{tool}`), live multi-repo UI
//! (`/ui`, `/ui/r/{repo}`, `/ui/merge/{id}` + `/api/v1/ui/*`), logo asset, health probe (`/healthz`),
//! and live Ephemeral Sandbox branch previews (`/preview/{repo}/{branch}/*`).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use conclave_core::merge::MergeStatus;
use serde_json::{Value, json};

use crate::engine::ConclaveEngine;
use crate::mcp::{JsonRpcRequest, call_tool, handle_rpc};

const UI_HTML: &str = include_str!("ui.html");
const LOGO_SVG: &str = include_str!("../../../assets/conclave-logo.svg");

pub fn router(engine: ConclaveEngine) -> Router {
    router_with_token(engine, None)
}

pub fn router_with_token(engine: ConclaveEngine, token: Option<String>) -> Router {
    let token = token.filter(|t| !t.trim().is_empty()).map(Arc::new);
    let auth_state = token.clone();
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/assets/conclave-logo.svg", get(asset_logo))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", get(logout))
        .route("/mcp", post(mcp_endpoint))
        .route("/api/v1/call/{tool}", post(rest_call_tool))
        .route("/api/v1/ui/state", get(api_ui_state))
        .route("/api/v1/ui/repo/{repo}", get(api_ui_repo))
        .route("/api/v1/ui/file/{repo}/{branch}/{*path}", get(api_ui_file))
        .route("/", get(ui_shell))
        .route("/ui", get(ui_shell))
        .route("/ui/r/{repo}", get(ui_shell))
        .route("/ui/r/{repo}/branch/{name}", get(ui_shell))
        .route("/ui/r/{repo}/query", get(ui_shell))
        .route("/ui/merge/{id}", get(ui_shell))
        .route("/preview/{repo}/{branch}", any(preview_root))
        .route("/preview/{repo}/{branch}/{*rest}", any(preview_subpath))
        .layer(middleware::from_fn_with_state(auth_state, auth_middleware))
        .layer(axum::Extension(token))
        .with_state(engine)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim() == name
        {
            return Some(v.trim());
        }
    }
    None
}

fn is_authorized(headers: &HeaderMap, expected: &str) -> bool {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(bearer) = auth.strip_prefix("Bearer ")
        && ct_eq(bearer.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(cookie) = extract_cookie(headers, "conclave_token")
        && ct_eq(cookie.as_bytes(), expected.as_bytes())
    {
        return true;
    }
    false
}

async fn auth_middleware(
    State(token): State<Option<Arc<String>>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(expected) = token else {
        return next.run(req).await;
    };
    let path = req.uri().path();
    if matches!(
        path,
        "/healthz" | "/assets/conclave-logo.svg" | "/login" | "/logout"
    ) {
        return next.run(req).await;
    }
    if is_authorized(req.headers(), expected.as_str()) {
        return next.run(req).await;
    }
    if path == "/" || path == "/ui" || path.starts_with("/ui/") {
        return Redirect::to("/login").into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

fn render_login(error: Option<&str>) -> Html<String> {
    let err_html = match error {
        Some(msg) => format!(
            r#"<div style="margin-bottom:12px;padding:8px 10px;border:1px solid rgba(180,35,24,.35);border-radius:3px;color:#b42318;font-family:ui-monospace,monospace;font-size:12px;background:#fdfcfa">{msg}</div>"#
        ),
        None => String::new(),
    };
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>Sign in · Conclave</title>
<link rel="icon" type="image/svg+xml" href="/assets/conclave-logo.svg"/>
<style>
  body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#f6f4ee;color:#10263a;font:13.5px/1.5 -apple-system,BlinkMacSystemFont,"Helvetica Neue",sans-serif}}
  .card{{width:360px;max-width:92vw;background:#fdfcfa;border:1px solid #d8d4c8;border-top:3px solid #10263a;border-radius:3px;padding:22px 24px}}
  .brand{{display:flex;align-items:center;gap:10px;font:700 14px ui-monospace,monospace;letter-spacing:.1em;margin-bottom:14px}}
  label{{display:block;font:700 10.5px ui-monospace,monospace;text-transform:uppercase;color:#6c7c8c;margin-bottom:5px}}
  input{{width:100%;box-sizing:border-box;padding:8px 10px;font:12.5px ui-monospace,monospace;border:1px solid #d8d4c8;border-radius:3px;background:#f6f4ee;color:#10263a;margin-bottom:14px}}
  input:focus{{outline:none;border-color:#10263a}}
  button{{width:100%;padding:8px 12px;border:1px solid #10263a;border-radius:3px;background:#10263a;color:#f6f4ee;font-weight:700;cursor:pointer}}
</style>
</head>
<body>
<form class="card" method="POST" action="/login">
  <div class="brand"><img src="/assets/conclave-logo.svg" width="21" height="20" alt=""/>CONCLAVE</div>
  {err_html}
  <label for="token">API Token</label>
  <input id="token" name="token" type="password" autocomplete="current-password" autofocus required placeholder="Enter CONCLAVE_TOKEN"/>
  <button type="submit">Sign in</button>
</form>
</body>
</html>"#
    ))
}

async fn login_page(axum::Extension(token): axum::Extension<Option<Arc<String>>>) -> Response {
    if token.is_none() {
        return Redirect::to("/ui").into_response();
    }
    render_login(None).into_response()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex, 16)
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn login_submit(
    axum::Extension(token): axum::Extension<Option<Arc<String>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(expected) = token else {
        return Redirect::to("/ui").into_response();
    };
    let raw = String::from_utf8_lossy(&body);
    let submitted = if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        v.get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        raw.split('&')
            .find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == "token"))
            .map(|(_, v)| percent_decode(v))
            .unwrap_or_default()
    };

    if !ct_eq(submitted.trim().as_bytes(), expected.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            render_login(Some("Invalid token")),
        )
            .into_response();
    }

    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"));
    let secure = if is_https { "; Secure" } else { "" };
    let cookie = format!(
        "conclave_token={}; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000{secure}",
        expected.as_str()
    );
    let mut resp = Redirect::to("/ui").into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn logout() -> Response {
    let mut resp = Redirect::to("/login").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("conclave_token=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"),
    );
    resp
}

async fn ui_shell() -> Html<&'static str> {
    Html(UI_HTML)
}

async fn asset_logo() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
        LOGO_SVG,
    )
}

async fn mcp_endpoint(
    State(engine): State<ConclaveEngine>,
    Json(req): Json<JsonRpcRequest>,
) -> Json<crate::mcp::JsonRpcResponse> {
    Json(handle_rpc(&engine, req).await)
}

async fn rest_call_tool(
    State(engine): State<ConclaveEngine>,
    Path(tool): Path<String>,
    Json(args): Json<Value>,
) -> Response {
    match call_tool(&engine, &tool, args).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_ui_state(State(engine): State<ConclaveEngine>) -> Response {
    let repos = match engine.repo_list().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let all_merges = engine.merge_list(None).await.unwrap_or_default();

    let mut total_symbols = 0usize;
    let mut total_open_merges = 0usize;
    let mut total_conflicts = 0usize;
    let mut repo_cards = Vec::with_capacity(repos.len());

    for r in repos {
        let branches = engine.branch_list(&r.name).await.unwrap_or_default();
        let sym_count = branches
            .iter()
            .find(|b| b.name == r.default_branch)
            .map(|b| b.working_tree.symbols.len())
            .unwrap_or(0);
        let open_merges = all_merges
            .iter()
            .filter(|m| m.start.repo == r.name && m.status == MergeStatus::Open)
            .count();
        let conflicts: usize = all_merges
            .iter()
            .filter(|m| m.start.repo == r.name && m.status == MergeStatus::Open)
            .map(|m| m.unresolved_conflicts().len())
            .sum();
        let checks = engine
            .store
            .list_checks(&r.name, None)
            .await
            .unwrap_or_default();
        let last_check = checks.last().cloned();
        let env_layers = branches.iter().filter(|b| b.env_layer.is_some()).count();

        total_symbols += sym_count;
        total_open_merges += open_merges;
        total_conflicts += conflicts;

        repo_cards.push(json!({
            "repo": r,
            "branches": branches.len(),
            "symbols": sym_count,
            "open_merges": open_merges,
            "unresolved_conflicts": conflicts,
            "env_layers": env_layers,
            "last_check": last_check,
        }));
    }

    Json(json!({
        "runtime": if engine.sock.is_some() { "alakir-app" } else { "in-memory" },
        "repos": repo_cards,
        "total_symbols": total_symbols,
        "open_merges": total_open_merges,
        "unresolved_conflicts": total_conflicts,
    }))
    .into_response()
}

async fn api_ui_repo(State(engine): State<ConclaveEngine>, Path(repo): Path<String>) -> Response {
    let meta = match engine.repo_get(&repo).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let branches = engine.branch_list(&repo).await.unwrap_or_default();
    let merges = engine.merge_list(Some(&repo)).await.unwrap_or_default();
    let checks = engine
        .store
        .list_checks(&repo, None)
        .await
        .unwrap_or_default();

    let env_json = if let Some(main_br) = branches.iter().find(|b| b.name == meta.default_branch)
        && let Some(h) = main_br.working_tree.files.get(".conclave/env.json")
        && let Ok(Some(bytes)) = engine.store.get_blob(h).await
    {
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        None
    };

    Json(json!({
        "repo": meta,
        "branches": branches,
        "merges": merges,
        "checks": checks,
        "env_json": env_json,
    }))
    .into_response()
}

async fn api_ui_file(
    State(engine): State<ConclaveEngine>,
    Path((repo, branch, path)): Path<(String, String, String)>,
) -> Response {
    let br = match engine.branch_get(&repo, &branch).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let clean = path.trim_start_matches('/');
    if let Some(hash) = br.working_tree.files.get(clean) {
        let bytes = engine
            .store
            .get_blob(hash)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        return Json(json!({
            "path": clean,
            "kind": "raw",
            "hash": hash,
            "bytes": bytes.len(),
            "source": String::from_utf8_lossy(&bytes),
        }))
        .into_response();
    }
    match engine.assemble_branch_module(&repo, &branch, clean).await {
        Ok(source) => Json(json!({
            "path": clean,
            "kind": "module",
            "source": source,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn preview_root(
    State(engine): State<ConclaveEngine>,
    Path((repo, branch)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    proxy_to_sandbox(engine, repo, branch, "/".into(), req).await
}

async fn preview_subpath(
    State(engine): State<ConclaveEngine>,
    Path((repo, branch, rest)): Path<(String, String, String)>,
    req: Request<Body>,
) -> Response {
    proxy_to_sandbox(engine, repo, branch, format!("/{rest}"), req).await
}

async fn proxy_to_sandbox(
    engine: ConclaveEngine,
    repo: String,
    branch: String,
    mut sub_path: String,
    req: Request<Body>,
) -> Response {
    if let Some(q) = req.uri().query() {
        sub_path.push('?');
        sub_path.push_str(q);
    }
    let method = req.method().as_str().to_string();
    let mut headers = Vec::new();
    for (k, v) in req.headers() {
        if let Ok(val) = v.to_str() {
            headers.push((k.as_str().to_string(), val.to_string()));
        }
    }
    let body_bytes = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("read preview body: {e}")).into_response();
        }
    };
    match engine
        .preview_proxy(&repo, &branch, &method, &sub_path, &headers, &body_bytes)
        .await
    {
        Ok(raw) => {
            let status = StatusCode::from_u16(raw.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut builder = Response::builder().status(status);
            for (k, v) in raw.headers {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "content-length" | "transfer-encoding" | "connection"
                ) {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            builder
                .body(Body::from(raw.body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
