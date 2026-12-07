//! Lightweight Language Server Protocol (`conclave lsp`) over stdio.
//!
//! Connects to a running `conclave serve` instance (discovered via `.conclave.json` in the checked-out
//! workspace or `--addr`), exposing:
//! - Diagnostics: per-symbol merge conflicts (Error), caller review items (Warning), notes (Hint)
//! - Code Lenses: `Take ours | Take theirs | Take base` on conflicts, `Ack` on review items
//! - Commands (`workspace/executeCommand`): resolves conflicts/reviews via Conclave and rewrites buffers
//! - Hover: symbol key, kind, base/ours/theirs preview, and callers/callees summary
//! - Call Hierarchy: incoming/outgoing symbol dependency traversal

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub addr: String,
    #[serde(default = "conclave_core::model::default_repo_name")]
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub merge_id: Option<String>,
}

pub struct LspState {
    pub default_addr: String,
    pub root_dir: Option<PathBuf>,
    pub meta: Option<WorkspaceMeta>,
    pub open_docs: BTreeMap<String, String>,
}

impl LspState {
    pub fn new(default_addr: String) -> Self {
        Self {
            default_addr,
            root_dir: None,
            meta: None,
            open_docs: BTreeMap::new(),
        }
    }

    pub fn load_meta_for(&mut self, dir: &Path) {
        self.root_dir = Some(dir.to_path_buf());
        let meta_path = dir.join(".conclave.json");
        if let Ok(raw) = fs::read_to_string(&meta_path)
            && let Ok(parsed) = serde_json::from_str::<WorkspaceMeta>(&raw)
        {
            self.meta = Some(parsed);
        }
    }

    pub fn addr(&self) -> &str {
        self.meta
            .as_ref()
            .map(|m| m.addr.as_str())
            .unwrap_or(&self.default_addr)
    }

    pub fn repo(&self) -> &str {
        self.meta
            .as_ref()
            .map(|m| m.repo.as_str())
            .unwrap_or(conclave_core::model::DEFAULT_REPO)
    }

    pub fn branch(&self) -> &str {
        self.meta
            .as_ref()
            .map(|m| m.branch.as_str())
            .unwrap_or("main")
    }

    pub fn merge_id(&self) -> Option<&str> {
        self.meta.as_ref().and_then(|m| m.merge_id.as_deref())
    }

    pub fn uri_to_module(&self, uri: &str) -> String {
        let path_str = uri.strip_prefix("file://").unwrap_or(uri);
        let p = Path::new(path_str);
        if let Some(root) = &self.root_dir
            && let Ok(rel) = p.strip_prefix(root)
        {
            return rel.to_string_lossy().replace('\\', "/");
        }
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path_str.to_string())
    }
}

pub async fn run_stdio_lsp(default_addr: String) -> Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut state = LspState::new(default_addr);

    while let Some(msg) = read_lsp_message(&mut stdin).await? {
        let replies = handle_lsp_message(&mut state, msg).await;
        for out in replies {
            write_lsp_message(&mut stdout, &out).await?;
        }
        if state.open_docs.contains_key("__shutdown_exit__") {
            break;
        }
    }
    Ok(())
}

pub async fn read_lsp_message<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().ok();
        }
    }
    let len = content_length.context("missing Content-Length header in LSP message")?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}

pub async fn write_lsp_message<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Pure request/notification dispatcher (also callable directly from tests).
pub async fn handle_lsp_message(state: &mut LspState, msg: Value) -> Vec<Value> {
    let id = msg.get("id").cloned();
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    match method.as_str() {
        "initialize" => {
            if let Some(uri) = params.pointer("/rootUri").and_then(Value::as_str) {
                let p = PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri));
                state.load_meta_for(&p);
            } else if let Some(rp) = params.pointer("/rootPath").and_then(Value::as_str) {
                state.load_meta_for(Path::new(rp));
            }
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {
                    "capabilities": {
                        "textDocumentSync": 1,
                        "hoverProvider": true,
                        "codeLensProvider": { "resolveProvider": false },
                        "callHierarchyProvider": true,
                        "executeCommandProvider": {
                            "commands": [
                                "conclave.resolve",
                                "conclave.ackReview"
                            ]
                        }
                    },
                    "serverInfo": { "name": "conclave-lsp", "version": env!("CARGO_PKG_VERSION") }
                }
            })]
        }
        "shutdown" => vec![json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(Value::Null),
            "result": Value::Null
        })],
        "exit" => {
            state
                .open_docs
                .insert("__shutdown_exit__".into(), String::new());
            Vec::new()
        }
        "textDocument/didOpen" => {
            if let (Some(uri), Some(text)) = (
                params.pointer("/textDocument/uri").and_then(Value::as_str),
                params.pointer("/textDocument/text").and_then(Value::as_str),
            ) {
                state.open_docs.insert(uri.to_string(), text.to_string());
                let diags = compute_diagnostics(state, uri, text).await;
                return vec![json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": uri, "diagnostics": diags }
                })];
            }
            Vec::new()
        }
        "textDocument/didChange" => {
            if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str)
                && let Some(text) = params
                    .pointer("/contentChanges/0/text")
                    .and_then(Value::as_str)
            {
                state.open_docs.insert(uri.to_string(), text.to_string());
                let diags = compute_diagnostics(state, uri, text).await;
                return vec![json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": uri, "diagnostics": diags }
                })];
            }
            Vec::new()
        }
        "textDocument/codeLens" => {
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = state.open_docs.get(uri).cloned().unwrap_or_default();
            let lenses = compute_code_lenses(state, uri, &text).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": lenses
            })]
        }
        "textDocument/hover" => {
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                .unwrap_or("");
            let line = params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let text = state.open_docs.get(uri).cloned().unwrap_or_default();
            let hover = compute_hover(state, uri, &text, line).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": hover
            })]
        }
        "textDocument/prepareCallHierarchy" => {
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                .unwrap_or("");
            let line = params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let text = state.open_docs.get(uri).cloned().unwrap_or_default();
            let items = prepare_call_hierarchy(state, uri, &text, line).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": items
            })]
        }
        "callHierarchy/incomingCalls" => {
            let name = params
                .pointer("/item/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let calls = call_hierarchy_query(state, "callers-of", name).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": calls
            })]
        }
        "callHierarchy/outgoingCalls" => {
            let name = params
                .pointer("/item/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let calls = call_hierarchy_query(state, "callees-of", name).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": calls
            })]
        }
        "workspace/executeCommand" => {
            let cmd = params.get("command").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let res = execute_command(state, cmd, &args).await;
            vec![json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": res
            })]
        }
        _ => {
            if let Some(req_id) = id {
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": Value::Null
                })]
            } else {
                Vec::new()
            }
        }
    }
}

fn find_symbol_line(doc_text: &str, symbol_name: &str) -> u32 {
    for (idx, line) in doc_text.lines().enumerate() {
        if line.contains(symbol_name) {
            return idx as u32;
        }
    }
    0
}

async fn compute_diagnostics(state: &LspState, uri: &str, text: &str) -> Vec<Value> {
    let Some(mid) = state.merge_id() else {
        return Vec::new();
    };
    let Ok(merge) = call_server(state.addr(), "merge_status", &json!({ "merge_id": mid })).await
    else {
        return Vec::new();
    };
    let module = state.uri_to_module(uri);
    let mut diags = Vec::new();
    let resolved = merge["resolved"].as_object();
    if let Some(conflicts) = merge["start"]["conflicts"].as_array() {
        for c in conflicts {
            let key = c["key"].as_str().unwrap_or("");
            if resolved.is_some_and(|r| r.contains_key(key)) {
                continue;
            }
            if c["module"].as_str() != Some(module.as_str()) {
                continue;
            }
            let name = c["name"].as_str().unwrap_or(key);
            let line = find_symbol_line(text, name);
            diags.push(json!({
                "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 80 } },
                "severity": 1,
                "source": "conclave",
                "message": format!("Merge conflict on symbol '{name}' ({key})")
            }));
        }
    }
    let acked = merge["acked_reviews"].as_object();
    if let Some(reviews) = merge["start"]["review_items"].as_array() {
        for r in reviews {
            let rid = r["id"].as_str().unwrap_or("");
            if acked.is_some_and(|a| a.contains_key(rid)) {
                continue;
            }
            if r["caller_module"].as_str() != Some(module.as_str()) {
                continue;
            }
            let cname = r["caller_name"].as_str().unwrap_or("");
            let line = find_symbol_line(text, cname);
            diags.push(json!({
                "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 80 } },
                "severity": 2,
                "source": "conclave",
                "message": r["reason"].as_str().unwrap_or("Review caller impact")
            }));
        }
    }
    diags
}

async fn compute_code_lenses(state: &LspState, uri: &str, text: &str) -> Vec<Value> {
    let Some(mid) = state.merge_id() else {
        return Vec::new();
    };
    let Ok(merge) = call_server(state.addr(), "merge_status", &json!({ "merge_id": mid })).await
    else {
        return Vec::new();
    };
    let module = state.uri_to_module(uri);
    let mut lenses = Vec::new();
    let resolved = merge["resolved"].as_object();
    if let Some(conflicts) = merge["start"]["conflicts"].as_array() {
        for c in conflicts {
            let key = c["key"].as_str().unwrap_or("");
            if resolved.is_some_and(|r| r.contains_key(key)) {
                continue;
            }
            if c["module"].as_str() != Some(module.as_str()) {
                continue;
            }
            let name = c["name"].as_str().unwrap_or(key);
            let line = find_symbol_line(text, name);
            let range = json!({ "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } });
            for (title, choice) in [
                ("Take ours", "take_ours"),
                ("Take theirs", "take_theirs"),
                ("Take base", "take_base"),
            ] {
                lenses.push(json!({
                    "range": range,
                    "command": {
                        "title": title,
                        "command": "conclave.resolve",
                        "arguments": [mid, key, choice]
                    }
                }));
            }
        }
    }
    let acked = merge["acked_reviews"].as_object();
    if let Some(reviews) = merge["start"]["review_items"].as_array() {
        for r in reviews {
            let rid = r["id"].as_str().unwrap_or("");
            if acked.is_some_and(|a| a.contains_key(rid)) {
                continue;
            }
            if r["caller_module"].as_str() != Some(module.as_str()) {
                continue;
            }
            let line = find_symbol_line(text, r["caller_name"].as_str().unwrap_or(""));
            lenses.push(json!({
                "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } },
                "command": {
                    "title": "Ack review",
                    "command": "conclave.ackReview",
                    "arguments": [mid, rid]
                }
            }));
        }
    }
    lenses
}

async fn compute_hover(state: &LspState, uri: &str, text: &str, line: usize) -> Value {
    let module = state.uri_to_module(uri);
    let target_line = text.lines().nth(line).unwrap_or("");
    let Ok(syms) = call_server(
        state.addr(),
        "symbol_query",
        &json!({ "repo": state.repo(), "branch": state.branch(), "query": format!("module:{module}") }),
    )
    .await
    else {
        return Value::Null;
    };
    let Some(arr) = syms.as_array() else {
        return Value::Null;
    };
    for sym in arr {
        let name = sym
            .pointer("/version/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !name.is_empty() && target_line.contains(name) {
            let key = sym["key"].as_str().unwrap_or("");
            let kind = sym
                .pointer("/version/kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let refs = sym
                .pointer("/version/refs")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("**Conclave Symbol** `{name}` ({kind})\n- Key: `{key}`\n- Refs: `{refs}`")
                }
            });
        }
    }
    Value::Null
}

async fn prepare_call_hierarchy(state: &LspState, uri: &str, text: &str, line: usize) -> Value {
    let module = state.uri_to_module(uri);
    let target_line = text.lines().nth(line).unwrap_or("");
    let Ok(syms) = call_server(
        state.addr(),
        "symbol_query",
        &json!({ "repo": state.repo(), "branch": state.branch(), "query": format!("module:{module}") }),
    )
    .await
    else {
        return json!([]);
    };
    let mut items = Vec::new();
    if let Some(arr) = syms.as_array() {
        for sym in arr {
            let name = sym
                .pointer("/version/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !name.is_empty() && target_line.contains(name) {
                items.push(json!({
                    "name": name,
                    "kind": 12,
                    "uri": uri,
                    "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 80 } },
                    "selectionRange": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 80 } }
                }));
                break;
            }
        }
    }
    json!(items)
}

async fn call_hierarchy_query(state: &LspState, op: &str, name: &str) -> Value {
    let Ok(hits) = call_server(
        state.addr(),
        "symbol_query",
        &json!({ "repo": state.repo(), "branch": state.branch(), "query": format!("{op}:{name}") }),
    )
    .await
    else {
        return json!([]);
    };
    let mut out = Vec::new();
    if let Some(arr) = hits.as_array() {
        for h in arr {
            let hname = h
                .pointer("/version/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let hmod = h
                .pointer("/version/module")
                .and_then(Value::as_str)
                .unwrap_or("");
            let uri = state
                .root_dir
                .as_ref()
                .map(|r| format!("file://{}", r.join(hmod).display()))
                .unwrap_or_else(|| format!("file:///{hmod}"));
            let item = json!({
                "name": hname,
                "kind": 12,
                "uri": uri,
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 80 } },
                "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 80 } }
            });
            if op == "callers-of" {
                out.push(json!({ "from": item, "fromRanges": [] }));
            } else {
                out.push(json!({ "to": item, "fromRanges": [] }));
            }
        }
    }
    json!(out)
}

async fn execute_command(state: &LspState, cmd: &str, args: &[Value]) -> Value {
    match cmd {
        "conclave.resolve" if args.len() >= 3 => {
            let mid = args[0].as_str().unwrap_or("");
            let key = args[1].as_str().unwrap_or("");
            let choice = args[2].as_str().unwrap_or("take_ours");
            call_server(
                state.addr(),
                "merge_resolve",
                &json!({
                    "merge_id": mid,
                    "key": key,
                    "resolution": { "choice": choice }
                }),
            )
            .await
            .unwrap_or_else(|e| json!({ "error": e.to_string() }))
        }
        "conclave.ackReview" if args.len() >= 2 => {
            let mid = args[0].as_str().unwrap_or("");
            let rid = args[1].as_str().unwrap_or("");
            call_server(
                state.addr(),
                "merge_ack",
                &json!({ "merge_id": mid, "review_id": rid }),
            )
            .await
            .unwrap_or_else(|e| json!({ "error": e.to_string() }))
        }
        _ => json!({ "error": format!("unknown command '{cmd}'") }),
    }
}

async fn call_server(addr: &str, tool: &str, args: &Value) -> Result<Value> {
    let body = serde_json::to_vec(args)?;
    let mut stream = TcpStream::connect(addr).await?;
    let auth_hdr = std::env::var("CONCLAVE_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /api/v1/call/{tool} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut resp = Vec::new();
    reader.read_to_end(&mut resp).await?;
    if status >= 400 {
        bail!("HTTP {status}: {}", String::from_utf8_lossy(&resp));
    }
    Ok(serde_json::from_slice(&resp)?)
}
