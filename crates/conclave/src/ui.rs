//! Axum HTTP router: MCP (`/mcp`), REST tool API (`/api/v1/call`), server-rendered UI (`/ui`),
//! health probe (`/healthz`), and live Ephemeral Sandbox branch previews (`/preview/<branch>/*`).

use std::collections::BTreeMap;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::ConclaveEngine;
use crate::mcp::{JsonRpcRequest, call_tool, handle_rpc};

pub fn router(engine: ConclaveEngine) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/mcp", post(mcp_endpoint))
        .route("/api/v1/call/{tool}", post(rest_call_tool))
        .route("/", get(ui_overview))
        .route("/ui", get(ui_overview))
        .route("/ui/branch/{name}", get(ui_branch))
        .route("/ui/merge/{id}", get(ui_merge))
        .route("/ui/query", get(ui_query))
        .route("/preview/{branch}", any(preview_root))
        .route("/preview/{branch}/{*rest}", any(preview_subpath))
        .with_state(engine)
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

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page_shell(title: &str, body: &str) -> Html<String> {
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>{title} · Conclave</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --fg:#e6edf3; --muted:#8b949e; --accent:#58a6ff; --ok:#3fb950; --warn:#d29922; --err:#f85149; --border:#30363d; }}
  body {{ margin:0; font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; background:var(--bg); color:var(--fg); }}
  header {{ display:flex; gap:16px; align-items:center; padding:12px 24px; border-bottom:1px solid var(--border); background:var(--card); }}
  header a {{ color:var(--fg); text-decoration:none; font-weight:600; }}
  header a.brand {{ color:var(--accent); font-size:16px; }}
  main {{ max-width:1100px; margin:24px auto; padding:0 24px; }}
  .card {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:16px; margin-bottom:16px; }}
  table {{ width:100%; border-collapse:collapse; }}
  th,td {{ text-align:left; padding:8px; border-bottom:1px solid var(--border); vertical-align:top; }}
  th {{ color:var(--muted); font-weight:600; }}
  code,pre {{ font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12px; }}
  pre {{ background:#090c10; padding:12px; border-radius:6px; overflow:auto; border:1px solid var(--border); }}
  .badge {{ display:inline-block; padding:2px 8px; border-radius:12px; font-size:11px; border:1px solid var(--border); color:var(--muted); }}
  .badge.ok {{ color:var(--ok); border-color:var(--ok); }}
  .badge.err {{ color:var(--err); border-color:var(--err); }}
  .badge.warn {{ color:var(--warn); border-color:var(--warn); }}
  a {{ color:var(--accent); }}
  input {{ background:#090c10; color:var(--fg); border:1px solid var(--border); border-radius:6px; padding:6px 10px; min-width:300px; }}
  button {{ background:var(--accent); color:#0d1117; border:0; border-radius:6px; padding:6px 14px; font-weight:600; cursor:pointer; }}
</style>
</head>
<body>
<header>
  <a class="brand" href="/ui">Conclave</a>
  <a href="/ui">Overview</a>
  <a href="/ui/query?branch=main">Symbol Query</a>
</header>
<main>{body}</main>
</body>
</html>"#,
        title = esc(title),
        body = body
    ))
}

async fn ui_overview(State(engine): State<ConclaveEngine>) -> Html<String> {
    let branches = engine.branch_list().await.unwrap_or_default();
    let merges = engine.merge_list().await.unwrap_or_default();
    let checks = engine.store.list_checks(None).await.unwrap_or_default();

    let mut b_rows = String::new();
    for b in &branches {
        let head = b
            .head
            .as_ref()
            .map(|h| h.0.chars().take(19).collect::<String>())
            .unwrap_or_else(|| "—".into());
        let layer = b
            .env_layer
            .as_deref()
            .map(|l| l.chars().take(19).collect::<String>())
            .unwrap_or_else(|| "—".into());
        let db = b.db_branch.as_deref().unwrap_or("—");
        b_rows.push_str(&format!(
            "<tr><td><a href=\"/ui/branch/{n}\"><b>{n}</b></a></td><td><code>{head}</code></td><td>{}</td><td><code>{layer}</code></td><td><code>{db}</code></td><td><a href=\"/preview/{n}/\">preview</a></td></tr>",
            b.working_tree.symbols.len(),
            n = esc(&b.name),
            head = esc(&head),
            layer = esc(&layer),
            db = esc(db),
        ));
    }

    let mut m_rows = String::new();
    for m in &merges {
        let unresolved = m.unresolved_conflicts().len();
        let badge = if unresolved > 0 {
            format!("<span class=\"badge err\">{unresolved} conflicts</span>")
        } else {
            format!("<span class=\"badge ok\">{:?}</span>", m.status)
        };
        m_rows.push_str(&format!(
            "<tr><td><a href=\"/ui/merge/{id}\"><code>{id}</code></a></td><td>{} → {}</td><td>{badge}</td><td>{} review</td></tr>",
            esc(&m.start.source_branch),
            esc(&m.start.target_branch),
            m.open_reviews().len(),
            id = esc(&m.start.id),
        ));
    }

    let mut c_rows = String::new();
    for c in checks.iter().rev().take(10) {
        let badge = if c.ok {
            "<span class=\"badge ok\">pass</span>"
        } else {
            "<span class=\"badge err\">fail</span>"
        };
        c_rows.push_str(&format!(
            "<tr><td>{}</td><td>{badge}</td><td>{} ms</td><td>{} run / {} skipped</td></tr>",
            esc(&c.branch),
            c.duration_ms,
            c.affected_tests.len(),
            c.skipped_tests.len(),
        ));
    }

    let body = format!(
        r#"<div class="card"><h2>Branches</h2><table><tr><th>Branch</th><th>Head</th><th>Symbols</th><th>ALSB Layer</th><th>DB Branch</th><th>Live</th></tr>{b_rows}</table></div>
<div class="card"><h2>Merges</h2><table><tr><th>ID</th><th>Direction</th><th>Status</th><th>Reviews</th></tr>{m_rows}</table></div>
<div class="card"><h2>Recent Sandbox Checks</h2><table><tr><th>Branch</th><th>Result</th><th>Duration</th><th>Incremental Tests</th></tr>{c_rows}</table></div>"#
    );
    page_shell("Overview", &body)
}

async fn ui_branch(State(engine): State<ConclaveEngine>, Path(name): Path<String>) -> Html<String> {
    let Ok(br) = engine.branch_get(&name).await else {
        return page_shell("Not Found", "<div class=\"card\">Branch not found.</div>");
    };
    let syms = engine
        .resolve_tree_symbols(&br.working_tree)
        .await
        .unwrap_or_default();
    let commits = engine.log(&name, 10).await.unwrap_or_default();

    let mut by_mod: BTreeMap<String, Vec<(String, String, String, String)>> = BTreeMap::new();
    for (k, v) in &syms {
        by_mod.entry(v.module.clone()).or_default().push((
            k.0.clone(),
            v.kind.as_str().to_string(),
            v.name.clone(),
            v.text.clone(),
        ));
    }

    let mut mod_html = String::new();
    for (m, list) in by_mod {
        mod_html.push_str(&format!("<h3>{}</h3>", esc(&m)));
        for (k, kind, sname, text) in list {
            mod_html.push_str(&format!(
                "<div class=\"card\"><span class=\"badge\">{kind}</span> <b>{sname}</b> <code>{k}</code><pre>{text}</pre></div>",
                kind = esc(&kind),
                sname = esc(&sname),
                k = esc(&k),
                text = esc(&text),
            ));
        }
    }

    let mut log_html = String::new();
    for c in commits {
        log_html.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
            esc(&c.id.0.chars().take(19).collect::<String>()),
            esc(&c.message),
            esc(&c.author),
        ));
    }

    let body = format!(
        r#"<div class="card"><h2>Branch: {name}</h2><p><a href="/ui/query?branch={name}">Query symbols</a> · <a href="/preview/{name}/">Open live preview</a></p></div>
<div class="card"><h3>Recent Commits</h3><table><tr><th>Commit</th><th>Message</th><th>Author</th></tr>{log_html}</table></div>
{mod_html}"#,
        name = esc(&name),
    );
    page_shell(&format!("Branch {name}"), &body)
}

async fn ui_merge(State(engine): State<ConclaveEngine>, Path(id): Path<String>) -> Html<String> {
    let Ok(m) = engine.merge_status(&id).await else {
        return page_shell("Not Found", "<div class=\"card\">Merge not found.</div>");
    };
    let mut conf_html = String::new();
    for c in &m.start.conflicts {
        let ours = c
            .ours
            .as_ref()
            .map(|v| v.text.as_str())
            .unwrap_or("<deleted>");
        let theirs = c
            .theirs
            .as_ref()
            .map(|v| v.text.as_str())
            .unwrap_or("<deleted>");
        let status = if m.resolved.contains_key(&c.key) {
            "<span class=\"badge ok\">resolved</span>"
        } else {
            "<span class=\"badge err\">unresolved</span>"
        };
        conf_html.push_str(&format!(
            "<div class=\"card\">{status} <b>{}</b> (<code>{}</code>) in <code>{}</code><h4>Ours</h4><pre>{}</pre><h4>Theirs</h4><pre>{}</pre></div>",
            esc(&c.name),
            esc(&c.key.0),
            esc(&c.module),
            esc(ours),
            esc(theirs),
        ));
    }
    let mut rev_html = String::new();
    for r in &m.start.review_items {
        let ack = if m.acked_reviews.contains_key(&r.id) {
            "<span class=\"badge ok\">acked</span>"
        } else {
            "<span class=\"badge warn\">open</span>"
        };
        rev_html.push_str(&format!(
            "<tr><td>{ack}</td><td><code>{}</code></td><td>{}</td></tr>",
            esc(&r.caller_module),
            esc(&r.reason),
        ));
    }
    let body = format!(
        r#"<div class="card"><h2>Merge {} ({} → {})</h2><p>Status: <b>{:?}</b></p></div>
<h3>Conflicts ({})</h3>{conf_html}
<div class="card"><h3>Caller Review Items</h3><table><tr><th>Status</th><th>Caller Module</th><th>Reason</th></tr>{rev_html}</table></div>"#,
        esc(&m.start.id),
        esc(&m.start.source_branch),
        esc(&m.start.target_branch),
        m.status,
        m.start.conflicts.len(),
    );
    page_shell(&format!("Merge {id}"), &body)
}

#[derive(Deserialize)]
struct QueryParams {
    branch: Option<String>,
    q: Option<String>,
}

async fn ui_query(
    State(engine): State<ConclaveEngine>,
    Query(params): Query<QueryParams>,
) -> Html<String> {
    let branch = params.branch.unwrap_or_else(|| "main".into());
    let q = params.q.unwrap_or_default();
    let hits = engine.symbol_query(&branch, &q).await.unwrap_or_default();
    let mut rows = String::new();
    for h in &hits {
        rows.push_str(&format!(
            "<tr><td><span class=\"badge\">{}</span></td><td><b>{}</b></td><td><code>{}</code></td><td><code>{}</code></td></tr>",
            esc(h.version.kind.as_str()),
            esc(&h.version.name),
            esc(&h.version.module),
            esc(&h.key.0),
        ));
    }
    let body = format!(
        r#"<div class="card">
<form method="GET" action="/ui/query">
  <input type="hidden" name="branch" value="{branch}"/>
  <input type="text" name="q" value="{q}" placeholder="kind:function callers-of:checkout module:src/"/>
  <button type="submit">Query</button>
</form>
</div>
<div class="card"><h3>Matches ({})</h3><table><tr><th>Kind</th><th>Name</th><th>Module</th><th>Key</th></tr>{rows}</table></div>"#,
        hits.len(),
        branch = esc(&branch),
        q = esc(&q),
    );
    page_shell("Symbol Query", &body)
}

async fn preview_root(
    State(engine): State<ConclaveEngine>,
    Path(branch): Path<String>,
    req: Request<Body>,
) -> Response {
    proxy_to_sandbox(engine, branch, "/".into(), req).await
}

async fn preview_subpath(
    State(engine): State<ConclaveEngine>,
    Path((branch, rest)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    proxy_to_sandbox(engine, branch, format!("/{rest}"), req).await
}

async fn proxy_to_sandbox(
    engine: ConclaveEngine,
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
        .preview_proxy(&branch, &method, &sub_path, &headers, &body_bytes)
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
