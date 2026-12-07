//! Streamable HTTP JSON-RPC 2.0 MCP server (`/mcp`) and REST tool dispatch.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow};
use conclave_core::merge::Resolution;
use conclave_core::model::SymbolKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::ConclaveEngine;

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "guide",
            "description": "Explain Conclave's multi-repo symbol-level VCS model, merge workflow, and Alakir sandbox/DB primitives.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "repo_list",
            "description": "List all repositories hosted in this Conclave instance.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "repo_create",
            "description": "Create a new repository with an initial 'main' branch.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "github_remote": { "type": "string" }
                }
            }
        },
        {
            "name": "repo_delete",
            "description": "Delete a repository along with all its branches, merges, checks, preview sandboxes, and CoW DB branches.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": { "name": { "type": "string" } }
            }
        },
        {
            "name": "branch_list",
            "description": "List all branches in a repository with head commit, cached env CAS layer, and Mini-Neon DB branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": { "repo": { "type": "string" } }
            }
        },
        {
            "name": "branch_create",
            "description": "Create a new branch in a repository (and O(1) Mini-Neon CoW DB branch if configured in .conclave/env.json).",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "name"],
                "properties": {
                    "repo": { "type": "string" },
                    "name": { "type": "string" },
                    "from": { "type": "string", "default": "main" }
                }
            }
        },
        {
            "name": "branch_delete",
            "description": "Delete a non-default branch along with its preview sandbox and CoW DB branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "name"],
                "properties": {
                    "repo": { "type": "string" },
                    "name": { "type": "string" }
                }
            }
        },
        {
            "name": "import_files",
            "description": "Import a map of relative file paths to source text into a repo branch (TS/JS parsed into symbols with rename detection).",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "files"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "files": { "type": "object", "additionalProperties": { "type": "string" } }
                }
            }
        },
        {
            "name": "symbol_get",
            "description": "Fetch a symbol by its stable SymbolKey on a repo branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "key"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "key": { "type": "string" }
                }
            }
        },
        {
            "name": "symbol_put",
            "description": "Create or update a single top-level TS/JS symbol on a repo branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "module", "text"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "key": { "type": "string" },
                    "module": { "type": "string" },
                    "order": { "type": "integer" },
                    "text": { "type": "string" }
                }
            }
        },
        {
            "name": "symbol_delete",
            "description": "Delete a symbol from a repo branch working tree.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "key"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "key": { "type": "string" }
                }
            }
        },
        {
            "name": "symbol_query",
            "description": "Query symbols in a repo branch (e.g. 'kind:function callers-of:checkout module:src/').",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "query": { "type": "string", "default": "" }
                }
            }
        },
        {
            "name": "assemble_module",
            "description": "Render a module's deterministic assembled source code from its symbols.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "module"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "module": { "type": "string" }
                }
            }
        },
        {
            "name": "commit",
            "description": "Commit a repo branch working tree into an immutable content-addressed Commit.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "message"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "message": { "type": "string" },
                    "author": { "type": "string", "default": "agent" }
                }
            }
        },
        {
            "name": "log",
            "description": "List recent commits on a repo branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "limit": { "type": "integer", "default": 20 }
                }
            }
        },
        {
            "name": "merge_list",
            "description": "List merge sessions (optionally filtered to a single repo).",
            "inputSchema": {
                "type": "object",
                "properties": { "repo": { "type": "string" } }
            }
        },
        {
            "name": "merge_preview",
            "description": "Dry-run a 3-way symbol merge to inspect conflicts and caller blast-radius review items.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "source"],
                "properties": {
                    "repo": { "type": "string" },
                    "source": { "type": "string" },
                    "target": { "type": "string", "default": "main" }
                }
            }
        },
        {
            "name": "merge_start",
            "description": "Start a persisted event-sourced 3-way symbol merge session.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "source"],
                "properties": {
                    "repo": { "type": "string" },
                    "source": { "type": "string" },
                    "target": { "type": "string", "default": "main" }
                }
            }
        },
        {
            "name": "merge_status",
            "description": "Inspect live folded state of a merge session (conflicts, resolutions, review items).",
            "inputSchema": {
                "type": "object",
                "required": ["merge_id"],
                "properties": { "merge_id": { "type": "string" } }
            }
        },
        {
            "name": "merge_resolve",
            "description": "Resolve a per-symbol merge conflict (take_ours | take_theirs | take_base | delete | custom).",
            "inputSchema": {
                "type": "object",
                "required": ["merge_id", "key", "resolution"],
                "properties": {
                    "merge_id": { "type": "string" },
                    "key": { "type": "string" },
                    "resolution": { "type": "object" },
                    "note": { "type": "string" }
                }
            }
        },
        {
            "name": "merge_ack",
            "description": "Acknowledge a non-blocking semantic review item with an optional decision note.",
            "inputSchema": {
                "type": "object",
                "required": ["merge_id", "review_id"],
                "properties": {
                    "merge_id": { "type": "string" },
                    "review_id": { "type": "string" },
                    "note": { "type": "string" }
                }
            }
        },
        {
            "name": "merge_finish",
            "description": "Finalize a conflict-free merge session into a two-parent merge commit on the target branch.",
            "inputSchema": {
                "type": "object",
                "required": ["merge_id"],
                "properties": {
                    "merge_id": { "type": "string" },
                    "author": { "type": "string", "default": "agent" }
                }
            }
        },
        {
            "name": "env_build",
            "description": "Run .conclave/env.json setup inside an Alakir Ephemeral Sandbox with capture_layer=true and pin the ALSB CAS layer digest to the branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" }
                }
            }
        },
        {
            "name": "check_run",
            "description": "Run incremental typecheck/tests in an Alakir Ephemeral Sandbox mounting the branch's ALSB CAS layer.",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" },
                    "cmd": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "preview_start",
            "description": "Start (or return) the live preview sandbox for a repo branch, attaching its Mini-Neon CoW DB branch.",
            "inputSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": { "type": "string" },
                    "branch": { "type": "string", "default": "main" }
                }
            }
        },
        {
            "name": "github_import",
            "description": "Shallow-clone a GitHub repo/ref into a Conclave repo branch (auto-creates repo if omitted).",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "repo": { "type": "string" },
                    "url": { "type": "string" },
                    "ref": { "type": "string", "default": "main" },
                    "branch": { "type": "string", "default": "main" },
                    "token": { "type": "string" }
                }
            }
        },
        {
            "name": "github_push",
            "description": "Export a Conclave repo branch onto a GitHub branch (uses repo's github_remote if url omitted) and optionally open a PR.",
            "inputSchema": {
                "type": "object",
                "required": ["repo", "branch"],
                "properties": {
                    "repo": { "type": "string" },
                    "url": { "type": "string" },
                    "branch": { "type": "string" },
                    "remote_branch": { "type": "string" },
                    "pr": { "type": "string" },
                    "message": { "type": "string" },
                    "token": { "type": "string" }
                }
            }
        }
    ])
}

pub async fn handle_rpc(engine: &ConclaveEngine, req: JsonRpcRequest) -> JsonRpcResponse {
    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "conclave", "version": env!("CARGO_PKG_VERSION") }
            })),
            error: None,
        },
        "notifications/initialized" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({})),
            error: None,
        },
        "tools/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({ "tools": tool_definitions() })),
            error: None,
        },
        "tools/call" => {
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(engine, name, args).await {
                Ok(val) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
                        }],
                        "structuredContent": val
                    })),
                    error: None,
                },
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "isError": true,
                        "content": [{ "type": "text", "text": e.to_string() }]
                    })),
                    error: None,
                },
            }
        }
        other => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("unknown method '{other}'"),
            }),
        },
    }
}

pub async fn call_tool(engine: &ConclaveEngine, name: &str, args: Value) -> Result<Value> {
    let str_arg = |k: &str, default: &str| -> String {
        args.get(k)
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_string()
    };
    let opt_str =
        |k: &str| -> Option<String> { args.get(k).and_then(Value::as_str).map(str::to_string) };
    let req_str = |k: &str| -> Result<String> {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("missing required argument '{k}'"))
    };

    match name {
        "guide" => Ok(json!({
            "name": "conclave",
            "model": "Multi-repo symbol-level source control natively powered by Alakir (S3 CAS + Mini-Neon CoW branches + Ephemeral Sandboxes).",
            "rules": [
                "Each Conclave instance hosts multiple repositories (`repo_create` / `repo_list` / `github_import`); immutable objects deduplicate globally in Alakir S3 CAS.",
                "Each top-level TS/JS declaration and each import binding is an immutable content-addressed SymbolVersion under a stable ULID SymbolKey.",
                "Renames keep the SymbolKey; 3-way merges resolve per symbol field-by-field (module, order, name, text).",
                "Merge state is an immutable MergeStart + append-only MergeEvent log folded into live state.",
                "Checks & previews run in Alakir Ephemeral Sandboxes mounting cached ALSB CAS layers and O(1) Mini-Neon CoW DB branches."
            ]
        })),
        "repo_list" => Ok(serde_json::to_value(engine.repo_list().await?)?),
        "repo_create" => {
            let r = engine
                .repo_create(
                    &req_str("name")?,
                    opt_str("description"),
                    opt_str("github_remote"),
                )
                .await?;
            Ok(serde_json::to_value(r)?)
        }
        "repo_delete" => {
            engine.repo_delete(&req_str("name")?).await?;
            Ok(json!({ "ok": true }))
        }
        "branch_list" => Ok(serde_json::to_value(
            engine.branch_list(&req_str("repo")?).await?,
        )?),
        "branch_create" => {
            let b = engine
                .branch_create(
                    &req_str("repo")?,
                    &req_str("name")?,
                    &str_arg("from", "main"),
                )
                .await?;
            Ok(serde_json::to_value(b)?)
        }
        "branch_delete" => {
            engine
                .branch_delete(&req_str("repo")?, &req_str("name")?)
                .await?;
            Ok(json!({ "ok": true }))
        }
        "import_files" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let files: BTreeMap<String, String> = serde_json::from_value(
                args.get("files")
                    .cloned()
                    .ok_or_else(|| anyhow!("missing 'files' object"))?,
            )?;
            Ok(serde_json::to_value(
                engine.import_files(&repo, &branch, files).await?,
            )?)
        }
        "symbol_get" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let key = SymbolKey(req_str("key")?);
            Ok(serde_json::to_value(
                engine.symbol_get(&repo, &branch, &key).await?,
            )?)
        }
        "symbol_put" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let key = opt_str("key").map(SymbolKey);
            let module = req_str("module")?;
            let order = args.get("order").and_then(Value::as_u64).map(|n| n as u32);
            let text = req_str("text")?;
            Ok(serde_json::to_value(
                engine
                    .symbol_put(&repo, &branch, key, &module, order, &text)
                    .await?,
            )?)
        }
        "symbol_delete" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let key = SymbolKey(req_str("key")?);
            let deleted = engine.symbol_delete(&repo, &branch, &key).await?;
            Ok(json!({ "deleted": deleted }))
        }
        "symbol_query" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let query = str_arg("query", "");
            Ok(serde_json::to_value(
                engine.symbol_query(&repo, &branch, &query).await?,
            )?)
        }
        "assemble_module" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let module = req_str("module")?;
            let source = engine
                .assemble_branch_module(&repo, &branch, &module)
                .await?;
            Ok(json!({ "repo": repo, "branch": branch, "module": module, "source": source }))
        }
        "commit" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let msg = req_str("message")?;
            let author = str_arg("author", "agent");
            Ok(serde_json::to_value(
                engine.commit(&repo, &branch, &msg, &author).await?,
            )?)
        }
        "log" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            Ok(serde_json::to_value(
                engine.log(&repo, &branch, limit).await?,
            )?)
        }
        "merge_list" => {
            let repo = opt_str("repo");
            Ok(serde_json::to_value(
                engine.merge_list(repo.as_deref()).await?,
            )?)
        }
        "merge_preview" => {
            let repo = req_str("repo")?;
            let source = req_str("source")?;
            let target = str_arg("target", "main");
            Ok(serde_json::to_value(
                engine.merge_preview(&repo, &source, &target).await?,
            )?)
        }
        "merge_start" => {
            let repo = req_str("repo")?;
            let source = req_str("source")?;
            let target = str_arg("target", "main");
            Ok(serde_json::to_value(
                engine.merge_start(&repo, &source, &target).await?,
            )?)
        }
        "merge_status" => {
            let mid = req_str("merge_id")?;
            Ok(serde_json::to_value(engine.merge_status(&mid).await?)?)
        }
        "merge_resolve" => {
            let mid = req_str("merge_id")?;
            let key = SymbolKey(req_str("key")?);
            let resolution: Resolution = serde_json::from_value(
                args.get("resolution")
                    .cloned()
                    .ok_or_else(|| anyhow!("missing 'resolution'"))?,
            )?;
            let note = opt_str("note");
            Ok(serde_json::to_value(
                engine.merge_resolve(&mid, key, resolution, note).await?,
            )?)
        }
        "merge_ack" => {
            let mid = req_str("merge_id")?;
            let rev_id = req_str("review_id")?;
            let note = opt_str("note");
            Ok(serde_json::to_value(
                engine.merge_ack(&mid, rev_id, note).await?,
            )?)
        }
        "merge_finish" => {
            let mid = req_str("merge_id")?;
            let author = str_arg("author", "agent");
            Ok(serde_json::to_value(
                engine.merge_finish(&mid, &author).await?,
            )?)
        }
        "env_build" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            Ok(serde_json::to_value(
                engine.env_build(&repo, &branch).await?,
            )?)
        }
        "check_run" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let cmd = args
                .get("cmd")
                .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
            Ok(serde_json::to_value(
                engine.check_run(&repo, &branch, cmd).await?,
            )?)
        }
        "preview_start" => {
            let repo = req_str("repo")?;
            let branch = str_arg("branch", "main");
            let id = engine.preview_ensure(&repo, &branch).await?;
            Ok(json!({
                "repo": repo,
                "branch": branch,
                "sandbox_id": id,
                "url": format!("/preview/{repo}/{branch}/")
            }))
        }
        "github_import" => {
            let repo = opt_str("repo");
            let url = req_str("url")?;
            let git_ref = str_arg("ref", "main");
            let branch = str_arg("branch", "main");
            let token = args.get("token").and_then(Value::as_str);
            let res = crate::github::github_import(
                engine,
                repo.as_deref(),
                &url,
                &git_ref,
                &branch,
                token,
            )
            .await?;
            Ok(serde_json::to_value(res)?)
        }
        "github_push" => {
            let repo = req_str("repo")?;
            let url = opt_str("url");
            let branch = req_str("branch")?;
            let remote_branch = args
                .get("remote_branch")
                .and_then(Value::as_str)
                .unwrap_or(&branch);
            let pr_base = args.get("pr").and_then(Value::as_str);
            let msg = args.get("message").and_then(Value::as_str);
            let token = args.get("token").and_then(Value::as_str);
            let res = crate::github::github_push(
                engine,
                crate::github::GithubPushParams {
                    repo: &repo,
                    url: url.as_deref(),
                    branch: &branch,
                    remote_branch,
                    pr_base,
                    message: msg,
                    token,
                },
            )
            .await?;
            Ok(serde_json::to_value(res)?)
        }
        other => Err(anyhow!("unknown tool '{other}'")),
    }
}
