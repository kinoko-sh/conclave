//! Axum HTTP router: MCP (`/mcp`), REST tool API (`/api/v1/call/{tool}`), live multi-repo UI
//! (`/ui`, `/ui/r/{repo}`, `/ui/merge/{id}` + `/api/v1/ui/*`), logo asset, health probe (`/healthz`),
//! and live Ephemeral Sandbox branch previews (`/preview/{repo}/{branch}/*`).

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use conclave_core::merge::MergeStatus;
use serde_json::{Value, json};

use crate::engine::ConclaveEngine;
use crate::mcp::{JsonRpcRequest, call_tool, handle_rpc};

const UI_HTML: &str = include_str!("ui.html");
const LOGO_SVG: &str = include_str!("../../../assets/conclave-logo.svg");

pub fn router(engine: ConclaveEngine) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/mcp", post(mcp_endpoint))
        .route("/api/v1/call/{tool}", post(rest_call_tool))
        .route("/api/v1/ui/state", get(api_ui_state))
        .route("/api/v1/ui/repo/{repo}", get(api_ui_repo))
        .route("/assets/conclave-logo.svg", get(asset_logo))
        .route("/", get(ui_shell))
        .route("/ui", get(ui_shell))
        .route("/ui/r/{repo}", get(ui_shell))
        .route("/ui/r/{repo}/branch/{name}", get(ui_shell))
        .route("/ui/r/{repo}/query", get(ui_shell))
        .route("/ui/merge/{id}", get(ui_shell))
        .route("/preview/{repo}/{branch}", any(preview_root))
        .route("/preview/{repo}/{branch}/{*rest}", any(preview_subpath))
        .with_state(engine)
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
