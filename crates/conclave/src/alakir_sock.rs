//! Zero-dependency HTTP/1.1 client over Alakir's per-allocation Unix domain socket (`ALAKIR_SOCK`).
//!
//! Talks directly to Alakir's native primitives:
//! - S3 CAS (`/v1/cas`)
//! - Mini-Neon Postgres SQL & CoW branches (`/v1/db/<db>/{sql,branches}`)
//! - Ephemeral Sandboxes (`/v1/sandbox/{exec,start,<id>,<id>/http}`)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone)]
pub struct AlakirSockClient {
    sock_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RawHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CasPutResponse {
    pub digest: String,
    pub len: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlQueryResponse {
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub rows: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    pub rows_affected: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxDbAttach {
    pub db: String,
    pub branch: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxExecRequest {
    pub cmd: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub files_b64: BTreeMap<String, String>,
    #[serde(default)]
    pub capture_layer: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub cpu_millicores: Option<u32>,
    #[serde(default)]
    pub disk_mb: Option<u64>,
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default)]
    pub db: Option<SandboxDbAttach>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxTimings {
    pub setup_ms: u64,
    pub exec_ms: u64,
    pub diff_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxExecResponse {
    pub exit_code: i32,
    pub timed_out: bool,
    pub stdout_b64: String,
    pub stderr_b64: String,
    #[serde(default)]
    pub diff_files_b64: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_paths: Vec<String>,
    #[serde(default)]
    pub layer_digest: Option<String>,
    #[serde(default)]
    pub connects: Vec<String>,
    #[serde(default)]
    pub timings: SandboxTimings,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxStartRequest {
    pub cmd: Vec<String>,
    pub port: u16,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub files_b64: BTreeMap<String, String>,
    #[serde(default)]
    pub idle_timeout_ms: u64,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub cpu_millicores: Option<u32>,
    #[serde(default)]
    pub disk_mb: Option<u64>,
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default)]
    pub db: Option<SandboxDbAttach>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxStartResponse {
    pub id: String,
    pub ready_ms: u64,
}

impl AlakirSockClient {
    pub fn new(sock_path: impl AsRef<Path>) -> Self {
        Self {
            sock_path: sock_path.as_ref().to_path_buf(),
        }
    }

    pub fn from_env() -> Option<Self> {
        std::env::var("ALAKIR_SOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .map(Self::new)
    }

    pub fn path(&self) -> &Path {
        &self.sock_path
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        extra_headers: &[(String, String)],
        body: &[u8],
    ) -> Result<RawHttpResponse> {
        let mut stream = UnixStream::connect(&self.sock_path)
            .await
            .with_context(|| format!("connect ALAKIR_SOCK {}", self.sock_path.display()))?;

        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        for (k, v) in extra_headers {
            if !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']) {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).await?;
        if !body.is_empty() {
            stream.write_all(body).await?;
        }
        stream.flush().await?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .context("invalid HTTP status line from ALAKIR_SOCK")?;

        let mut headers = Vec::new();
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                if key.eq_ignore_ascii_case("content-length") {
                    content_length = val.parse().ok();
                }
                headers.push((key, val));
            }
        }

        let mut resp_body = Vec::new();
        if !method.eq_ignore_ascii_case("HEAD") {
            if let Some(len) = content_length {
                resp_body.resize(len, 0);
                reader.read_exact(&mut resp_body).await?;
            } else {
                reader.read_to_end(&mut resp_body).await?;
            }
        }

        Ok(RawHttpResponse {
            status,
            headers,
            body: resp_body,
        })
    }

    pub async fn cas_put(&self, bytes: &[u8]) -> Result<String> {
        let resp = self
            .request(
                "POST",
                "/v1/cas",
                Some("application/octet-stream"),
                &[],
                bytes,
            )
            .await?;
        if resp.status != 200 {
            bail!(
                "ALAKIR_SOCK CAS put failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        let parsed: CasPutResponse = serde_json::from_slice(&resp.body)?;
        Ok(parsed.digest)
    }

    pub async fn cas_get(&self, digest: &str) -> Result<Option<Vec<u8>>> {
        let resp = self
            .request("GET", &format!("/v1/cas/{digest}"), None, &[], &[])
            .await?;
        if resp.status == 404 {
            return Ok(None);
        }
        if resp.status != 200 {
            bail!(
                "ALAKIR_SOCK CAS get failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(Some(resp.body))
    }

    pub async fn db_sql(
        &self,
        db: &str,
        branch: Option<&str>,
        sql: &str,
    ) -> Result<SqlQueryResponse> {
        let path = match branch {
            Some(b) if b != "main" => format!("/v1/db/{db}/sql?branch={b}"),
            _ => format!("/v1/db/{db}/sql"),
        };
        let payload = serde_json::to_vec(&serde_json::json!({ "sql": sql }))?;
        let resp = self
            .request("POST", &path, Some("application/json"), &[], &payload)
            .await?;
        if resp.status != 200 {
            bail!(
                "ALAKIR_SOCK DB sql failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(serde_json::from_slice(&resp.body)?)
    }

    pub async fn db_create_branch(&self, db: &str, name: &str, parent: &str) -> Result<()> {
        let payload = serde_json::to_vec(&serde_json::json!({
            "name": name,
            "parent": parent,
        }))?;
        let resp = self
            .request(
                "POST",
                &format!("/v1/db/{db}/branches"),
                Some("application/json"),
                &[],
                &payload,
            )
            .await?;
        if resp.status != 200 && resp.status != 409 {
            bail!(
                "ALAKIR_SOCK create DB branch failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(())
    }

    pub async fn db_delete_branch(&self, db: &str, name: &str) -> Result<()> {
        let resp = self
            .request(
                "DELETE",
                &format!("/v1/db/{db}/branches/{name}"),
                None,
                &[],
                &[],
            )
            .await?;
        if resp.status != 200 && resp.status != 404 {
            bail!(
                "ALAKIR_SOCK delete DB branch failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(())
    }

    pub async fn sandbox_exec(&self, req: &SandboxExecRequest) -> Result<SandboxExecResponse> {
        let payload = serde_json::to_vec(req)?;
        let resp = self
            .request(
                "POST",
                "/v1/sandbox/exec",
                Some("application/json"),
                &[],
                &payload,
            )
            .await?;
        if resp.status != 200 {
            bail!(
                "ALAKIR_SOCK sandbox exec failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(serde_json::from_slice(&resp.body)?)
    }

    pub async fn sandbox_start(&self, req: &SandboxStartRequest) -> Result<SandboxStartResponse> {
        let payload = serde_json::to_vec(req)?;
        let resp = self
            .request(
                "POST",
                "/v1/sandbox/start",
                Some("application/json"),
                &[],
                &payload,
            )
            .await?;
        if resp.status != 200 {
            bail!(
                "ALAKIR_SOCK sandbox start failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        Ok(serde_json::from_slice(&resp.body)?)
    }

    pub async fn sandbox_stop(&self, id: &str) -> Result<()> {
        let _ = self
            .request("DELETE", &format!("/v1/sandbox/{id}"), None, &[], &[])
            .await?;
        Ok(())
    }

    pub async fn sandbox_proxy_http(
        &self,
        id: &str,
        method: &str,
        sub_path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<RawHttpResponse> {
        let sub = sub_path.trim_start_matches('/');
        let path = if sub.is_empty() {
            format!("/v1/sandbox/{id}/http")
        } else {
            format!("/v1/sandbox/{id}/http/{sub}")
        };
        self.request(method, &path, None, headers, body).await
    }
}
