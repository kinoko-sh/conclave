use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use conclave::alakir_sock::AlakirSockClient;
use conclave::engine::ConclaveEngine;
use conclave::store::{AlakirStore, ConclaveStore, MemoryStore};
use conclave::ui;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Parser)]
#[command(
    name = "conclave",
    version,
    about = "Symbol-level source control built natively on Alakir primitives"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the Conclave HTTP/MCP/UI server (auto-uses ALAKIR_SOCK when present, else in-memory).
    Serve {
        #[arg(long, env = "HOST", default_value = "0.0.0.0")]
        host: String,
        #[arg(long, env = "PORT", default_value_t = 8080)]
        port: u16,
        /// Mini-Neon database name on ALAKIR_SOCK.
        #[arg(long, env = "CONCLAVE_DB", default_value = "conclave")]
        db: String,
        /// Optional API token protecting UI, MCP, API, and previews.
        #[arg(long, env = "CONCLAVE_TOKEN")]
        token: Option<String>,
        /// Force in-memory backend even if ALAKIR_SOCK is set.
        #[arg(long)]
        memory: bool,
    },
    /// Push a local directory of files onto a Conclave repo branch and commit.
    Push {
        dir: PathBuf,
        /// Target repository slug (defaults to directory name; auto-created if absent).
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "push from local directory")]
        message: String,
        #[arg(long, env = "CONCLAVE_ADDR", default_value = "127.0.0.1:8080")]
        addr: String,
    },
    /// Checkout assembled files of a repo branch (or `merge:<id>`) to a local directory with `.conclave.json`.
    Checkout {
        repo: String,
        target: String,
        dest: PathBuf,
        #[arg(long, env = "CONCLAVE_ADDR", default_value = "127.0.0.1:8080")]
        addr: String,
    },
    /// Run the Conclave Language Server (LSP over stdio) for editor conflict lenses & call hierarchy.
    Lsp {
        #[arg(long, env = "CONCLAVE_ADDR", default_value = "127.0.0.1:8080")]
        addr: String,
    },
    /// Invoke any Conclave MCP tool via JSON from the shell.
    Call {
        tool: String,
        #[arg(default_value = "{}")]
        json_args: String,
        #[arg(long, env = "CONCLAVE_ADDR", default_value = "127.0.0.1:8080")]
        addr: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Serve {
            host,
            port,
            db,
            token,
            memory,
        } => {
            let sock = if memory {
                None
            } else {
                AlakirSockClient::from_env()
            };
            let store: Arc<dyn ConclaveStore> = if let Some(ref s) = sock {
                eprintln!(
                    "conclave: connecting to ALAKIR_SOCK={} (db={db})",
                    s.path().display()
                );
                Arc::new(AlakirStore::connect(s.clone(), &db).await?)
            } else {
                eprintln!("conclave: starting with in-memory store (no ALAKIR_SOCK)");
                Arc::new(MemoryStore::new())
            };
            let engine = ConclaveEngine::new(store, sock).await?;
            let auth_enabled = token.as_deref().is_some_and(|t| !t.trim().is_empty());
            let app = ui::router_with_token(engine, token);
            let bind_addr = format!("{host}:{port}");
            let listener = TcpListener::bind(&bind_addr)
                .await
                .with_context(|| format!("bind {bind_addr}"))?;
            eprintln!(
                "conclave listening on http://{bind_addr} (MCP: /mcp, UI: /ui, auth={})",
                if auth_enabled { "token" } else { "open" }
            );
            axum::serve(listener, app).await?;
            Ok(())
        }
        Commands::Push {
            dir,
            repo,
            branch,
            message,
            addr,
        } => {
            let repo_slug = repo.unwrap_or_else(|| {
                fs::canonicalize(&dir)
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "default".into())
            });
            let _ = post_tool(
                &addr,
                "repo_create",
                &serde_json::json!({ "name": repo_slug }),
            )
            .await;
            let mut files = BTreeMap::new();
            collect_push_files(&dir, &dir, &mut files)?;
            let imp = post_tool(
                &addr,
                "import_files",
                &serde_json::json!({ "repo": repo_slug, "branch": branch, "files": files }),
            )
            .await?;
            let com = post_tool(
                &addr,
                "commit",
                &serde_json::json!({ "repo": repo_slug, "branch": branch, "message": message, "author": "cli" }),
            )
            .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({ "repo": repo_slug, "import": imp, "commit": com })
                )?
            );
            Ok(())
        }
        Commands::Checkout {
            repo,
            target,
            dest,
            addr,
        } => {
            let (branch, merge_id) = if let Some(mid) = target.strip_prefix("merge:") {
                let m = post_tool(
                    &addr,
                    "merge_status",
                    &serde_json::json!({ "merge_id": mid }),
                )
                .await?;
                let tgt = m
                    .pointer("/start/target_branch")
                    .and_then(|v| v.as_str())
                    .unwrap_or("main")
                    .to_string();
                (tgt, Some(mid.to_string()))
            } else {
                (target, None)
            };
            let syms = post_tool(
                &addr,
                "symbol_query",
                &serde_json::json!({ "repo": repo, "branch": branch, "query": "" }),
            )
            .await?;
            let mut modules = std::collections::BTreeSet::new();
            if let Some(arr) = syms.as_array() {
                for item in arr {
                    if let Some(m) = item.pointer("/version/module").and_then(|v| v.as_str()) {
                        modules.insert(m.to_string());
                    }
                }
            }
            fs::create_dir_all(&dest)?;
            for m in &modules {
                let res = post_tool(
                    &addr,
                    "assemble_module",
                    &serde_json::json!({ "repo": repo, "branch": branch, "module": m }),
                )
                .await?;
                if let Some(src) = res.get("source").and_then(|v| v.as_str()) {
                    let target_file = dest.join(m);
                    if let Some(p) = target_file.parent() {
                        fs::create_dir_all(p)?;
                    }
                    fs::write(&target_file, src)?;
                }
            }
            let meta = conclave::lsp::WorkspaceMeta {
                addr: addr.clone(),
                repo: repo.clone(),
                branch: branch.clone(),
                merge_id,
            };
            fs::write(
                dest.join(".conclave.json"),
                serde_json::to_vec_pretty(&meta)?,
            )?;
            println!(
                "checked out {} modules ({repo}/{branch}) to {}",
                modules.len(),
                dest.display()
            );
            Ok(())
        }
        Commands::Lsp { addr } => conclave::lsp::run_stdio_lsp(addr).await,
        Commands::Call {
            tool,
            json_args,
            addr,
        } => {
            let args: serde_json::Value = serde_json::from_str(&json_args)?;
            let res = post_tool(&addr, &tool, &args).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
    }
}

fn collect_push_files(base: &Path, cur: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    for ent in fs::read_dir(cur)? {
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".git" | ".jj" | "node_modules" | "target" | "dist" | ".next"
        ) {
            continue;
        }
        let path = ent.path();
        if path.is_dir() {
            collect_push_files(base, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)?
                .to_string_lossy()
                .replace('\\', "/");
            if let Ok(text) = fs::read_to_string(&path) {
                out.insert(rel, text);
            }
        }
    }
    Ok(())
}

async fn post_tool(addr: &str, tool: &str, args: &serde_json::Value) -> Result<serde_json::Value> {
    let body = serde_json::to_vec(args)?;
    let mut stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connect conclave at {addr}"))?;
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
