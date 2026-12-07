use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use conclave::alakir_sock::AlakirSockClient;
use conclave::engine::ConclaveEngine;
use conclave::mcp::{JsonRpcRequest, handle_rpc};
use conclave::store::{AlakirStore, MemoryStore};
use conclave::ui;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};

async fn http_call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or(&[]);
    let ct = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{ct}Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(payload).await.unwrap();
    }
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut resp = Vec::new();
    reader.read_to_end(&mut resp).await.unwrap();
    (status, resp)
}

#[tokio::test]
async fn test_mcp_symbol_workflow_merge_conflict_and_ui() {
    let engine = ConclaveEngine::new(Arc::new(MemoryStore::new()), None)
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, ui::router(engine)).await;
    });

    // 1. MCP initialize.
    let init_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    }))
    .unwrap();
    let (st, body) = http_call(addr, "POST", "/mcp", Some(&init_req)).await;
    assert_eq!(st, 200);
    let init_resp: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "conclave");

    let call_mcp = |id: u64, tool: &str, args: Value| {
        let tool = tool.to_string();
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }))
        .unwrap();
        async move {
            let (st, body) = http_call(addr, "POST", "/mcp", Some(&payload)).await;
            assert_eq!(st, 200);
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_ne!(
                v["result"]["isError"],
                json!(true),
                "tool {tool} failed: {v}"
            );
            v["result"]["structuredContent"].clone()
        }
    };

    // 2. Create two repos to prove strict isolation across identical branch/module names.
    let r1 = call_mcp(
        2,
        "repo_create",
        json!({ "name": "billing-api", "github_remote": "kinoko-sh/billing-api" }),
    )
    .await;
    assert_eq!(r1["name"], "billing-api");
    call_mcp(3, "repo_create", json!({ "name": "checkout-web" })).await;
    let repos = call_mcp(4, "repo_list", json!({})).await;
    assert_eq!(repos.as_array().unwrap().len(), 2);

    // 3. Import TS files onto billing-api/main and commit.
    let imp = call_mcp(
        5,
        "import_files",
        json!({
            "repo": "billing-api",
            "branch": "main",
            "files": {
                "src/math.ts": "export function price(x: number): number { return x * 10; }\n",
                "src/app.ts": "import { price } from \"./math\";\nexport function checkout(n: number) { return price(n); }\n"
            }
        }),
    )
    .await;
    assert_eq!(imp["modules_parsed"], 2);
    call_mcp(
        6,
        "commit",
        json!({ "repo": "billing-api", "branch": "main", "message": "init" }),
    )
    .await;

    // checkout-web/main must remain completely isolated (0 symbols).
    let other_syms = call_mcp(
        7,
        "symbol_query",
        json!({ "repo": "checkout-web", "branch": "main", "query": "" }),
    )
    .await;
    assert!(other_syms.as_array().unwrap().is_empty());

    // 4. Create branch `feat`, edit `price` on BOTH `main` and `feat` to produce a symbol conflict.
    call_mcp(
        8,
        "branch_create",
        json!({ "repo": "billing-api", "name": "feat", "from": "main" }),
    )
    .await;
    let syms = call_mcp(
        9,
        "symbol_query",
        json!({ "repo": "billing-api", "branch": "main", "query": "name:price" }),
    )
    .await;
    let price_key = syms[0]["key"].as_str().unwrap().to_string();

    call_mcp(
        10,
        "symbol_put",
        json!({
            "repo": "billing-api",
            "branch": "main",
            "key": price_key,
            "module": "src/math.ts",
            "text": "export function price(x: number): number { return x * 12; }"
        }),
    )
    .await;
    call_mcp(
        11,
        "commit",
        json!({ "repo": "billing-api", "branch": "main", "message": "main rate 12" }),
    )
    .await;

    call_mcp(
        12,
        "symbol_put",
        json!({
            "repo": "billing-api",
            "branch": "feat",
            "key": price_key,
            "module": "src/math.ts",
            "text": "export function price(x: number): number { return x * 15; }"
        }),
    )
    .await;
    call_mcp(
        13,
        "commit",
        json!({ "repo": "billing-api", "branch": "feat", "message": "feat rate 15" }),
    )
    .await;

    // 5. Start merge -> conflict detected -> resolve TakeTheirs -> finish merge (uses MergeStart.repo).
    let merge = call_mcp(
        14,
        "merge_start",
        json!({ "repo": "billing-api", "source": "feat", "target": "main" }),
    )
    .await;
    let merge_id = merge["start"]["id"].as_str().unwrap().to_string();
    assert_eq!(merge["start"]["repo"], "billing-api");
    assert_eq!(merge["start"]["conflicts"].as_array().unwrap().len(), 1);

    let billing_merges = call_mcp(15, "merge_list", json!({ "repo": "billing-api" })).await;
    assert_eq!(billing_merges.as_array().unwrap().len(), 1);
    let checkout_merges = call_mcp(16, "merge_list", json!({ "repo": "checkout-web" })).await;
    assert!(checkout_merges.as_array().unwrap().is_empty());

    call_mcp(
        17,
        "merge_resolve",
        json!({
            "merge_id": merge_id,
            "key": price_key,
            "resolution": { "choice": "take_theirs" },
            "note": "use feat rate 15"
        }),
    )
    .await;
    let merged_commit = call_mcp(18, "merge_finish", json!({ "merge_id": merge_id })).await;
    assert_eq!(merged_commit["parents"].as_array().unwrap().len(), 2);

    let assembled = call_mcp(
        19,
        "assemble_module",
        json!({ "repo": "billing-api", "branch": "main", "module": "src/math.ts" }),
    )
    .await;
    assert!(assembled["source"].as_str().unwrap().contains("x * 15"));

    // 6. Delete checkout-web and confirm billing-api is unaffected.
    call_mcp(20, "repo_delete", json!({ "name": "checkout-web" })).await;
    let repos_after = call_mcp(21, "repo_list", json!({})).await;
    assert_eq!(repos_after.as_array().unwrap().len(), 1);
    assert_eq!(repos_after[0]["name"], "billing-api");

    // 7. Verify live multi-repo UI shell, logo asset, and JSON state endpoints.
    let (st_ui, ui_body) = http_call(addr, "GET", "/ui", None).await;
    assert_eq!(st_ui, 200);
    assert!(String::from_utf8_lossy(&ui_body).contains("CONCLAVE"));
    let (st_logo, logo_body) = http_call(addr, "GET", "/assets/conclave-logo.svg", None).await;
    assert_eq!(st_logo, 200);
    assert!(String::from_utf8_lossy(&logo_body).contains("#1B4FD8"));
    let (st_state, state_body) = http_call(addr, "GET", "/api/v1/ui/state", None).await;
    assert_eq!(st_state, 200);
    let state_json: Value = serde_json::from_slice(&state_body).unwrap();
    assert_eq!(state_json["repos"][0]["repo"]["name"], "billing-api");
    let (st_repo, repo_body) = http_call(addr, "GET", "/api/v1/ui/repo/billing-api", None).await;
    assert_eq!(st_repo, 200);
    let repo_json: Value = serde_json::from_slice(&repo_body).unwrap();
    assert_eq!(repo_json["branches"].as_array().unwrap().len(), 2);
    assert_eq!(repo_json["merges"].as_array().unwrap().len(), 1);
    let (st_file, file_body) = http_call(
        addr,
        "GET",
        "/api/v1/ui/file/billing-api/main/src/math.ts",
        None,
    )
    .await;
    assert_eq!(st_file, 200);
    let file_json: Value = serde_json::from_slice(&file_body).unwrap();
    assert_eq!(file_json["kind"], "module");
    assert!(file_json["source"].as_str().unwrap().contains("x * 15"));

    srv.abort();
}

/// Full integration test exercising `AlakirStore` + `AlakirSockClient` over a real Unix domain socket
/// simulating Alakir's `/v1/cas`, `/v1/db/conclave/{sql,branches}`, and `/v1/sandbox/{exec,start,<id>/http}`
/// across multiple repos sharing CAS deduplication and namespaced Mini-Neon CoW branches.
#[tokio::test]
async fn test_alakir_sock_cas_db_branch_sandbox_layer_and_preview_e2e() {
    #[derive(Default)]
    struct MockAlakirState {
        cas: BTreeMap<String, Vec<u8>>,
        tables: BTreeMap<String, Vec<Vec<Value>>>,
        db_branches: Vec<String>,
        deleted_db_branches: Vec<String>,
        last_exec_layers: Vec<String>,
        last_exec_test_files: String,
        last_exec_repo: String,
    }

    fn col_index(tbl: &str, col: &str) -> usize {
        match (tbl, col) {
            ("conclave_repos", "name") => 0,
            ("conclave_branches", "id") => 0,
            ("conclave_branches", "repo") => 1,
            ("conclave_branches", "name") => 2,
            ("conclave_commits", "id") => 0,
            ("conclave_merges", "id") => 0,
            ("conclave_merges", "repo") => 1,
            ("conclave_merge_events", "seq") => 0,
            ("conclave_merge_events", "merge_id") => 1,
            ("conclave_checks", "seq") => 0,
            ("conclave_checks", "repo") => 1,
            ("conclave_checks", "branch") => 2,
            _ => 0,
        }
    }

    fn parse_where(tbl: &str, sql: &str) -> Vec<(usize, String)> {
        let Some(after_where) = sql.split("WHERE ").nth(1) else {
            return Vec::new();
        };
        let cond_part = after_where.split(" ORDER BY").next().unwrap_or(after_where);
        cond_part
            .split(" AND ")
            .filter_map(|clause| {
                let (lhs, rhs) = clause.split_once("= '")?;
                let col = lhs.trim();
                let val = rhs.split('\'').next()?;
                Some((col_index(tbl, col), val.to_string()))
            })
            .collect()
    }

    let state = Arc::new(Mutex::new(MockAlakirState::default()));
    let sock_path = PathBuf::from(format!("/tmp/conclave-ak-test-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();

    let st_clone = state.clone();
    let mock_daemon = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let st = st_clone.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" || h == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body).await;
                }
                let (status, ct, resp_body): (u16, &str, Vec<u8>) = if method == "POST"
                    && path == "/v1/cas"
                {
                    let d = conclave_core::model::ContentHash::of_bytes(&body).0;
                    st.lock().unwrap().cas.insert(d.clone(), body.clone());
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({ "digest": d, "len": body.len() })).unwrap(),
                    )
                } else if method == "GET" && path.starts_with("/v1/cas/") {
                    let d = &path["/v1/cas/".len()..];
                    match st.lock().unwrap().cas.get(d).cloned() {
                        Some(b) => (200, "application/octet-stream", b),
                        None => (
                            404,
                            "application/json",
                            b"{\"error\":\"not found\"}".to_vec(),
                        ),
                    }
                } else if method == "POST" && path == "/v1/db/conclave/branches" {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    st.lock()
                        .unwrap()
                        .db_branches
                        .push(req["name"].as_str().unwrap().to_string());
                    (200, "application/json", b"{\"ok\":true}".to_vec())
                } else if method == "DELETE" && path.starts_with("/v1/db/conclave/branches/") {
                    let name = &path["/v1/db/conclave/branches/".len()..];
                    st.lock()
                        .unwrap()
                        .deleted_db_branches
                        .push(name.to_string());
                    (200, "application/json", b"{\"ok\":true}".to_vec())
                } else if method == "POST" && path.starts_with("/v1/db/conclave/sql") {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let sql = req["sql"].as_str().unwrap();
                    let mut g = st.lock().unwrap();
                    let mut rows: Vec<Vec<Value>> = Vec::new();
                    let mut affected = 0u64;
                    if sql.starts_with("CREATE TABLE") {
                        // no-op
                    } else if sql.starts_with("INSERT INTO ") {
                        let tbl = sql.split_whitespace().nth(2).unwrap().to_string();
                        let vals_part = sql.split("VALUES (").nth(1).unwrap().trim_end_matches(')');
                        let vals: Vec<Value> = vals_part
                            .split(',')
                            .map(|s| {
                                let t = s.trim();
                                if let Some(stripped) =
                                    t.strip_prefix('\'').and_then(|x| x.strip_suffix('\''))
                                {
                                    Value::String(stripped.replace("''", "'"))
                                } else {
                                    Value::Number(t.parse::<i64>().unwrap_or(0).into())
                                }
                            })
                            .collect();
                        g.tables.entry(tbl).or_default().push(vals);
                        affected = 1;
                    } else if sql.starts_with("DELETE FROM ") {
                        let tbl = sql.split_whitespace().nth(2).unwrap().to_string();
                        let preds = parse_where(&tbl, sql);
                        let entry = g.tables.entry(tbl).or_default();
                        let before = entry.len();
                        entry.retain(|r| {
                            !preds
                                .iter()
                                .all(|(idx, val)| r.get(*idx).and_then(Value::as_str) == Some(val))
                        });
                        affected = (before - entry.len()) as u64;
                    } else if sql.starts_with("SELECT payload_b64 FROM ") {
                        let tbl = sql.split_whitespace().nth(3).unwrap().to_string();
                        let preds = parse_where(&tbl, sql);
                        let all = g.tables.get(&tbl).cloned().unwrap_or_default();
                        for r in all {
                            if preds
                                .iter()
                                .all(|(idx, val)| r.get(*idx).and_then(Value::as_str) == Some(val))
                            {
                                rows.push(vec![r.last().unwrap().clone()]);
                            }
                        }
                    }
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({ "columns": ["payload_b64"], "rows": rows, "rows_affected": affected })).unwrap(),
                    )
                } else if method == "POST" && path == "/v1/sandbox/exec" {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let mut g = st.lock().unwrap();
                    g.last_exec_layers = req["layers"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    g.last_exec_test_files = req["env"]["CONCLAVE_TEST_FILES"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    g.last_exec_repo = req["env"]["CONCLAVE_REPO"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let cap = req["capture_layer"].as_bool().unwrap_or(false);
                    let layer_digest = cap.then(|| {
                        "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                            .to_string()
                    });
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({
                            "exit_code": 0,
                            "timed_out": false,
                            "stdout_b64": base64::engine::general_purpose::STANDARD.encode(b"all tests passed\n"),
                            "stderr_b64": "",
                            "layer_digest": layer_digest,
                            "timings": { "setup_ms": 2, "exec_ms": 10, "diff_ms": 1, "total_ms": 13 }
                        }))
                        .unwrap(),
                    )
                } else if method == "POST" && path == "/v1/sandbox/start" {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({ "id": "sbp-1", "ready_ms": 12 })).unwrap(),
                    )
                } else if path.starts_with("/v1/sandbox/sbp-1/http") {
                    (
                        200,
                        "text/plain",
                        format!("live-preview:{path}").into_bytes(),
                    )
                } else {
                    (404, "application/json", b"{\"error\":\"unknown\"}".to_vec())
                };

                let hdr = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
            });
        }
    });

    let sock = AlakirSockClient::new(&sock_path);
    let store = Arc::new(
        AlakirStore::connect(sock.clone(), "conclave")
            .await
            .unwrap(),
    );
    let engine = ConclaveEngine::new(store, Some(sock)).await.unwrap();

    engine
        .repo_create("billing-api", Some("Billing service".into()), None)
        .await
        .unwrap();
    engine.repo_create("other-svc", None, None).await.unwrap();

    // Import app + .conclave/env.json referencing Mini-Neon DB `conclave`.
    let mut files = BTreeMap::new();
    files.insert(
        ".conclave/env.json".into(),
        serde_json::to_string(&json!({
            "setup": ["npm", "ci"],
            "test": ["npm", "test"],
            "start": ["node", "server.js"],
            "port": 3000,
            "db": "conclave"
        }))
        .unwrap(),
    );
    files.insert(
        "src/core.ts".into(),
        "export function tax(n: number) { return n * 0.1; }\n".into(),
    );
    files.insert(
        "src/core.test.ts".into(),
        "function t1() { return tax(10); }\n".into(),
    );
    files.insert(
        "src/unrelated.test.ts".into(),
        "function t2() { return 42; }\n".into(),
    );
    engine
        .import_files("billing-api", "main", files.clone())
        .await
        .unwrap();
    engine
        .commit("billing-api", "main", "init", "test")
        .await
        .unwrap();

    // Importing identical files into `other-svc` must reuse all symbol/file CAS blobs
    // (only +1 CAS blob for `other-svc/main`'s BranchState pointer row, not 4+ file/symbol blobs).
    let cas_before = state.lock().unwrap().cas.len();
    engine
        .import_files("other-svc", "main", files)
        .await
        .unwrap();
    assert_eq!(
        state.lock().unwrap().cas.len(),
        cas_before + 1,
        "identical symbol versions & files across repos must deduplicate in global CAS"
    );

    // Build ALSB CAS env layer via `/v1/sandbox/exec` (`capture_layer: true`).
    let built = engine.env_build("billing-api", "main").await.unwrap();
    assert!(built.layer_digest.starts_with("sha256:"));

    // Branch creation must fork a repo-namespaced Mini-Neon CoW DB branch (`billing-api--feat-ai`)!
    let feat = engine
        .branch_create("billing-api", "feat-ai", "main")
        .await
        .unwrap();
    assert_eq!(feat.db_branch.as_deref(), Some("billing-api--feat-ai"));
    assert_eq!(feat.env_layer.as_deref(), Some(built.layer_digest.as_str()));
    assert!(
        state
            .lock()
            .unwrap()
            .db_branches
            .contains(&"billing-api--feat-ai".to_string())
    );

    // Edit ONLY `tax` on `billing-api/feat-ai`, run `check_run` -> mounts `env_layer` & runs ONLY `src/core.test.ts`!
    let syms = engine
        .symbol_query("billing-api", "feat-ai", "name:tax")
        .await
        .unwrap();
    engine
        .symbol_put(
            "billing-api",
            "feat-ai",
            Some(syms[0].key.clone()),
            "src/core.ts",
            None,
            "export function tax(n: number) { return n * 0.2; }",
        )
        .await
        .unwrap();
    let chk = engine
        .check_run("billing-api", "feat-ai", None)
        .await
        .unwrap();
    assert!(chk.ok);
    assert_eq!(chk.repo, "billing-api");
    assert_eq!(chk.affected_tests, vec!["src/core.test.ts".to_string()]);
    assert_eq!(chk.skipped_tests, vec!["src/unrelated.test.ts".to_string()]);
    assert_eq!(
        state.lock().unwrap().last_exec_layers,
        vec![built.layer_digest.clone()]
    );
    assert_eq!(
        state.lock().unwrap().last_exec_test_files,
        "src/core.test.ts"
    );
    assert_eq!(state.lock().unwrap().last_exec_repo, "billing-api");

    // Live preview proxy via `/v1/sandbox/start` + `/v1/sandbox/<id>/http`.
    let prev = engine
        .preview_proxy("billing-api", "feat-ai", "GET", "/hello", &[], &[])
        .await
        .unwrap();
    assert_eq!(prev.status, 200);
    assert_eq!(
        String::from_utf8_lossy(&prev.body),
        "live-preview:/v1/sandbox/sbp-1/http/hello"
    );

    // Deleting `billing-api` cleans up its Mini-Neon CoW branch while preserving `other-svc`.
    engine.repo_delete("billing-api").await.unwrap();
    assert!(
        state
            .lock()
            .unwrap()
            .deleted_db_branches
            .contains(&"billing-api--feat-ai".to_string())
    );
    let remaining = engine.repo_list().await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "other-svc");

    // Quick sanity on direct MCP RPC call.
    let rpc = handle_rpc(
        &engine,
        JsonRpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(99)),
            method: "tools/list".into(),
            params: Value::Null,
        },
    )
    .await;
    assert!(rpc.result.unwrap()["tools"].as_array().unwrap().len() >= 25);

    mock_daemon.abort();
    let _ = std::fs::remove_file(&sock_path);
}

#[tokio::test]
async fn test_lsp_diagnostics_lenses_hover_call_hierarchy_and_github_slug() {
    // 1. GitHub repo normalization & traversal rejection.
    let (slug, url) = conclave::github::normalize_github_repo("kinoko-sh/conclave", None).unwrap();
    assert_eq!(slug, "kinoko-sh/conclave");
    assert_eq!(url, "https://github.com/kinoko-sh/conclave.git");
    let (_, tok_url) = conclave::github::normalize_github_repo(
        "https://github.com/kinoko-sh/conclave.git",
        Some("ghs_secret"),
    )
    .unwrap();
    assert_eq!(
        tok_url,
        "https://x-access-token:ghs_secret@github.com/kinoko-sh/conclave.git"
    );
    assert!(conclave::github::normalize_github_repo("../evil/repo", None).is_err());

    // 2. Spin up Conclave HTTP server with a conflicted merge and drive `conclave lsp` handlers.
    let engine = ConclaveEngine::new(Arc::new(MemoryStore::new()), None)
        .await
        .unwrap();
    engine.repo_create("billing-api", None, None).await.unwrap();
    let mut files = BTreeMap::new();
    files.insert(
        "src/math.ts".into(),
        "export function rate(x: number) { return x * 10; }\n".into(),
    );
    files.insert(
        "src/app.ts".into(),
        "export function total(x: number) { return rate(x); }\n".into(),
    );
    engine
        .import_files("billing-api", "main", files)
        .await
        .unwrap();
    engine
        .commit("billing-api", "main", "init", "test")
        .await
        .unwrap();
    engine
        .branch_create("billing-api", "feat", "main")
        .await
        .unwrap();
    let rate_key = engine
        .symbol_query("billing-api", "main", "name:rate")
        .await
        .unwrap()[0]
        .key
        .clone();
    engine
        .symbol_put(
            "billing-api",
            "main",
            Some(rate_key.clone()),
            "src/math.ts",
            None,
            "export function rate(x: number) { return x * 12; }",
        )
        .await
        .unwrap();
    engine
        .commit("billing-api", "main", "rate 12", "a")
        .await
        .unwrap();
    engine
        .symbol_put(
            "billing-api",
            "feat",
            Some(rate_key.clone()),
            "src/math.ts",
            None,
            "export function rate(x: number) { return x * 15; }",
        )
        .await
        .unwrap();
    engine
        .commit("billing-api", "feat", "rate 15", "b")
        .await
        .unwrap();
    let merge = engine
        .merge_start("billing-api", "feat", "main")
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, ui::router(engine)).await;
    });

    let ws_dir = std::env::temp_dir().join(format!("conclave-lsp-test-{}", std::process::id()));
    std::fs::create_dir_all(&ws_dir).unwrap();
    let meta = conclave::lsp::WorkspaceMeta {
        addr: addr.to_string(),
        repo: "billing-api".into(),
        branch: "main".into(),
        merge_id: Some(merge.start.id.clone()),
    };
    std::fs::write(
        ws_dir.join(".conclave.json"),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();

    let mut lsp = conclave::lsp::LspState::new(addr.to_string());
    let init_replies = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": format!("file://{}", ws_dir.display()) }
        }),
    )
    .await;
    assert_eq!(
        init_replies[0]["result"]["serverInfo"]["name"],
        "conclave-lsp"
    );

    let doc_uri = format!("file://{}/src/math.ts", ws_dir.display());
    let doc_text = "export function rate(x: number) { return x * 12; }\n";
    let open_replies = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": doc_uri, "text": doc_text } }
        }),
    )
    .await;
    assert_eq!(
        open_replies[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "expected 1 conflict diagnostic"
    );

    let lens_replies = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeLens",
            "params": { "textDocument": { "uri": doc_uri } }
        }),
    )
    .await;
    assert_eq!(
        lens_replies[0]["result"].as_array().unwrap().len(),
        3,
        "expected Take ours / Take theirs / Take base lenses"
    );

    // Call hierarchy incomingCalls for `rate` must find `total` in `src/app.ts`.
    let incoming = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "callHierarchy/incomingCalls",
            "params": { "item": { "name": "rate" } }
        }),
    )
    .await;
    assert_eq!(incoming[0]["result"][0]["from"]["name"], "total");

    // Resolve via `workspace/executeCommand` and verify diagnostics drop to 0!
    let _ = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "workspace/executeCommand",
            "params": {
                "command": "conclave.resolve",
                "arguments": [merge.start.id, rate_key.0, "take_theirs"]
            }
        }),
    )
    .await;
    let recheck = conclave::lsp::handle_lsp_message(
        &mut lsp,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": doc_uri },
                "contentChanges": [{ "text": doc_text }]
            }
        }),
    )
    .await;
    assert!(
        recheck[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "conflict diagnostic should clear after resolve command"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&ws_dir);
}

async fn http_call_with_headers(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or(&[]);
    let mut hdrs = String::new();
    for (k, v) in extra_headers {
        hdrs.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{hdrs}Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(payload).await.unwrap();
    }
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut resp_headers = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        resp_headers.push_str(&line);
    }
    let mut resp = Vec::new();
    reader.read_to_end(&mut resp).await.unwrap();
    (status, resp_headers, resp)
}

#[tokio::test]
async fn test_token_auth_gate_bearer_and_cookie() {
    let engine = ConclaveEngine::new(Arc::new(MemoryStore::new()), None)
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            ui::router_with_token(engine, Some("secret-tok-42".into())),
        )
        .await;
    });

    // Public endpoints stay accessible.
    let (st_h, _, _) = http_call_with_headers(addr, "GET", "/healthz", &[], None).await;
    assert_eq!(st_h, 200);
    let (st_l, _, _) =
        http_call_with_headers(addr, "GET", "/assets/conclave-logo.svg", &[], None).await;
    assert_eq!(st_l, 200);

    // Unauthenticated API -> 401, UI -> 303 redirect to /login.
    let (st_api, _, _) = http_call_with_headers(addr, "GET", "/api/v1/ui/state", &[], None).await;
    assert_eq!(st_api, 401);
    let (st_ui, ui_hdrs, _) = http_call_with_headers(addr, "GET", "/ui", &[], None).await;
    assert_eq!(st_ui, 303);
    assert!(ui_hdrs.to_ascii_lowercase().contains("location: /login"));

    // Bearer header unlocks API.
    let (st_ok, _, _) = http_call_with_headers(
        addr,
        "GET",
        "/api/v1/ui/state",
        &[("Authorization", "Bearer secret-tok-42")],
        None,
    )
    .await;
    assert_eq!(st_ok, 200);

    // Login form sets HttpOnly cookie that unlocks UI.
    let (st_bad_login, _, _) = http_call_with_headers(
        addr,
        "POST",
        "/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(b"token=wrong"),
    )
    .await;
    assert_eq!(st_bad_login, 401);

    let (st_login, login_hdrs, _) = http_call_with_headers(
        addr,
        "POST",
        "/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(b"token=secret-tok-42"),
    )
    .await;
    assert_eq!(st_login, 303);
    assert!(
        login_hdrs
            .to_ascii_lowercase()
            .contains("conclave_token=secret-tok-42")
    );

    let (st_ui_ok, _, _) = http_call_with_headers(
        addr,
        "GET",
        "/ui",
        &[("Cookie", "conclave_token=secret-tok-42")],
        None,
    )
    .await;
    assert_eq!(st_ui_ok, 200);

    srv.abort();
}
