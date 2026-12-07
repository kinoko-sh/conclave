//! Storage abstraction for Conclave:
//! - `MemoryStore`: instant in-memory backend for local dev & unit/integration tests.
//! - `AlakirStore`: native Alakir App backend — immutable objects (symbol versions, raw files,
//!   commits, merge starts) live in S3 CAS (`/v1/cas`), while mutable branch pointers, merge
//!   event logs, and check results live in Mini-Neon Postgres (`/v1/db/<db>/sql`).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use base64::Engine as _;
use conclave_core::merge::{MergeEvent, MergeStart};
use conclave_core::model::{BranchState, CheckResult, Commit, ContentHash, SymbolVersion};

use crate::alakir_sock::AlakirSockClient;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait ConclaveStore: Send + Sync {
    fn put_blob(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<ContentHash>>;
    fn get_blob(&self, hash: &ContentHash) -> BoxFuture<'_, Result<Option<Vec<u8>>>>;

    fn put_symbol_version(&self, ver: &SymbolVersion) -> BoxFuture<'_, Result<ContentHash>> {
        let bytes = serde_json::to_vec(ver).expect("serialize SymbolVersion");
        self.put_blob(bytes)
    }

    fn get_symbol_version(
        &self,
        hash: &ContentHash,
    ) -> BoxFuture<'_, Result<Option<SymbolVersion>>> {
        let hash = hash.clone();
        Box::pin(async move {
            let Some(raw) = self.get_blob(&hash).await? else {
                return Ok(None);
            };
            Ok(Some(serde_json::from_slice(&raw)?))
        })
    }

    fn put_commit(&self, commit: Commit) -> BoxFuture<'_, Result<()>>;
    fn get_commit(&self, id: &ContentHash) -> BoxFuture<'_, Result<Option<Commit>>>;

    fn list_branches(&self) -> BoxFuture<'_, Result<Vec<BranchState>>>;
    fn get_branch(&self, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>>;
    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>>;
    fn delete_branch(&self, name: &str) -> BoxFuture<'_, Result<bool>>;

    fn put_merge_start(&self, start: MergeStart) -> BoxFuture<'_, Result<()>>;
    fn get_merge_start(&self, id: &str) -> BoxFuture<'_, Result<Option<MergeStart>>>;
    fn list_merge_starts(&self) -> BoxFuture<'_, Result<Vec<MergeStart>>>;
    fn append_merge_event(&self, merge_id: &str, ev: MergeEvent) -> BoxFuture<'_, Result<()>>;
    fn get_merge_events(&self, merge_id: &str) -> BoxFuture<'_, Result<Vec<MergeEvent>>>;

    fn append_check(&self, check: CheckResult) -> BoxFuture<'_, Result<()>>;
    fn list_checks(&self, branch: Option<&str>) -> BoxFuture<'_, Result<Vec<CheckResult>>>;
}

// ── In-Memory Store (tests & local dev) ──────────────────────────────────────

#[derive(Default)]
struct MemState {
    blobs: BTreeMap<ContentHash, Vec<u8>>,
    commits: BTreeMap<ContentHash, Commit>,
    branches: BTreeMap<String, BranchState>,
    merges: BTreeMap<String, MergeStart>,
    merge_events: BTreeMap<String, Vec<MergeEvent>>,
    checks: Vec<CheckResult>,
}

#[derive(Default, Clone)]
pub struct MemoryStore {
    inner: Arc<RwLock<MemState>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ConclaveStore for MemoryStore {
    fn put_blob(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<ContentHash>> {
        Box::pin(async move {
            let h = ContentHash::of_bytes(&bytes);
            self.inner.write().unwrap().blobs.insert(h.clone(), bytes);
            Ok(h)
        })
    }

    fn get_blob(&self, hash: &ContentHash) -> BoxFuture<'_, Result<Option<Vec<u8>>>> {
        let hash = hash.clone();
        Box::pin(async move { Ok(self.inner.read().unwrap().blobs.get(&hash).cloned()) })
    }

    fn put_commit(&self, commit: Commit) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .commits
                .insert(commit.id.clone(), commit);
            Ok(())
        })
    }

    fn get_commit(&self, id: &ContentHash) -> BoxFuture<'_, Result<Option<Commit>>> {
        let id = id.clone();
        Box::pin(async move { Ok(self.inner.read().unwrap().commits.get(&id).cloned()) })
    }

    fn list_branches(&self) -> BoxFuture<'_, Result<Vec<BranchState>>> {
        Box::pin(async move {
            Ok(self
                .inner
                .read()
                .unwrap()
                .branches
                .values()
                .cloned()
                .collect())
        })
    }

    fn get_branch(&self, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>> {
        let name = name.to_string();
        Box::pin(async move { Ok(self.inner.read().unwrap().branches.get(&name).cloned()) })
    }

    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .branches
                .insert(branch.name.clone(), branch);
            Ok(())
        })
    }

    fn delete_branch(&self, name: &str) -> BoxFuture<'_, Result<bool>> {
        let name = name.to_string();
        Box::pin(async move { Ok(self.inner.write().unwrap().branches.remove(&name).is_some()) })
    }

    fn put_merge_start(&self, start: MergeStart) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .merges
                .insert(start.id.clone(), start);
            Ok(())
        })
    }

    fn get_merge_start(&self, id: &str) -> BoxFuture<'_, Result<Option<MergeStart>>> {
        let id = id.to_string();
        Box::pin(async move { Ok(self.inner.read().unwrap().merges.get(&id).cloned()) })
    }

    fn list_merge_starts(&self) -> BoxFuture<'_, Result<Vec<MergeStart>>> {
        Box::pin(async move {
            Ok(self
                .inner
                .read()
                .unwrap()
                .merges
                .values()
                .cloned()
                .collect())
        })
    }

    fn append_merge_event(&self, merge_id: &str, ev: MergeEvent) -> BoxFuture<'_, Result<()>> {
        let merge_id = merge_id.to_string();
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .merge_events
                .entry(merge_id)
                .or_default()
                .push(ev);
            Ok(())
        })
    }

    fn get_merge_events(&self, merge_id: &str) -> BoxFuture<'_, Result<Vec<MergeEvent>>> {
        let merge_id = merge_id.to_string();
        Box::pin(async move {
            Ok(self
                .inner
                .read()
                .unwrap()
                .merge_events
                .get(&merge_id)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn append_check(&self, check: CheckResult) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner.write().unwrap().checks.push(check);
            Ok(())
        })
    }

    fn list_checks(&self, branch: Option<&str>) -> BoxFuture<'_, Result<Vec<CheckResult>>> {
        let branch = branch.map(str::to_string);
        Box::pin(async move {
            let guard = self.inner.read().unwrap();
            Ok(guard
                .checks
                .iter()
                .filter(|c| branch.as_deref().is_none_or(|b| c.branch == b))
                .cloned()
                .collect())
        })
    }
}

// ── Alakir Primitive Store (S3 CAS + Mini-Neon Postgres via ALAKIR_SOCK) ─────

/// Stores immutable blobs in Alakir S3 CAS (`/v1/cas`) and structured VCS state
/// (branches, commits, merge logs, check results) in Mini-Neon Postgres (`/v1/db/<db>/sql`).
pub struct AlakirStore {
    sock: AlakirSockClient,
    db_name: String,
    /// Small in-process read-through cache for immutable CAS blobs.
    blob_cache: RwLock<BTreeMap<ContentHash, Vec<u8>>>,
}

impl AlakirStore {
    pub async fn connect(sock: AlakirSockClient, db_name: impl Into<String>) -> Result<Self> {
        let store = Self {
            sock,
            db_name: db_name.into(),
            blob_cache: RwLock::new(BTreeMap::new()),
        };
        store.init_schema().await?;
        Ok(store)
    }

    async fn init_schema(&self) -> Result<()> {
        for ddl in [
            "CREATE TABLE IF NOT EXISTS conclave_branches (name TEXT PRIMARY KEY, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_commits (id TEXT PRIMARY KEY, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_merges (id TEXT PRIMARY KEY, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_merge_events (seq BIGINT PRIMARY KEY, merge_id TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_checks (seq BIGINT PRIMARY KEY, branch TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
        ] {
            self.sock.db_sql(&self.db_name, None, ddl).await?;
        }
        Ok(())
    }

    fn sql_escape(s: &str) -> String {
        s.replace('\'', "''")
    }

    fn b64_json<T: serde::Serialize>(v: &T) -> Result<String> {
        let raw = serde_json::to_vec(v)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(raw))
    }

    fn from_b64_json<T: serde::de::DeserializeOwned>(val: &serde_json::Value) -> Result<T> {
        let s = val
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("expected base64 string column"))?;
        let raw = base64::engine::general_purpose::STANDARD.decode(s)?;
        Ok(serde_json::from_slice(&raw)?)
    }
}

impl ConclaveStore for AlakirStore {
    fn put_blob(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<ContentHash>> {
        Box::pin(async move {
            let expected = ContentHash::of_bytes(&bytes);
            if self.blob_cache.read().unwrap().contains_key(&expected) {
                return Ok(expected);
            }
            let digest = self.sock.cas_put(&bytes).await?;
            let hash = ContentHash(digest);
            let mut cache = self.blob_cache.write().unwrap();
            if cache.len() > 8192 {
                cache.clear();
            }
            cache.insert(hash.clone(), bytes);
            Ok(hash)
        })
    }

    fn get_blob(&self, hash: &ContentHash) -> BoxFuture<'_, Result<Option<Vec<u8>>>> {
        let hash = hash.clone();
        Box::pin(async move {
            if let Some(hit) = self.blob_cache.read().unwrap().get(&hash).cloned() {
                return Ok(Some(hit));
            }
            let fetched = self.sock.cas_get(&hash.0).await?;
            if let Some(ref bytes) = fetched {
                let mut cache = self.blob_cache.write().unwrap();
                if cache.len() > 8192 {
                    cache.clear();
                }
                cache.insert(hash, bytes.clone());
            }
            Ok(fetched)
        })
    }

    fn put_commit(&self, commit: Commit) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = Self::b64_json(&commit)?;
            let id = Self::sql_escape(&commit.id.0);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_commits WHERE id = '{id}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_commits (id, payload_b64) VALUES ('{id}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn get_commit(&self, id: &ContentHash) -> BoxFuture<'_, Result<Option<Commit>>> {
        let id = id.0.clone();
        Box::pin(async move {
            let esc = Self::sql_escape(&id);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("SELECT payload_b64 FROM conclave_commits WHERE id = '{esc}'"),
                )
                .await?;
            let Some(row) = res.rows.first() else {
                return Ok(None);
            };
            Ok(Some(Self::from_b64_json(&row[0])?))
        })
    }

    fn list_branches(&self) -> BoxFuture<'_, Result<Vec<BranchState>>> {
        Box::pin(async move {
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    "SELECT payload_b64 FROM conclave_branches ORDER BY name",
                )
                .await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(Self::from_b64_json(&row[0])?);
            }
            Ok(out)
        })
    }

    fn get_branch(&self, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>> {
        let name = name.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&name);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("SELECT payload_b64 FROM conclave_branches WHERE name = '{esc}'"),
                )
                .await?;
            let Some(row) = res.rows.first() else {
                return Ok(None);
            };
            Ok(Some(Self::from_b64_json(&row[0])?))
        })
    }

    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = Self::b64_json(&branch)?;
            let esc = Self::sql_escape(&branch.name);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_branches WHERE name = '{esc}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("INSERT INTO conclave_branches (name, payload_b64) VALUES ('{esc}', '{b64}')"),
                )
                .await?;
            Ok(())
        })
    }

    fn delete_branch(&self, name: &str) -> BoxFuture<'_, Result<bool>> {
        let name = name.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&name);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_branches WHERE name = '{esc}'"),
                )
                .await?;
            Ok(res.rows_affected > 0)
        })
    }

    fn put_merge_start(&self, start: MergeStart) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = Self::b64_json(&start)?;
            let esc = Self::sql_escape(&start.id);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_merges WHERE id = '{esc}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_merges (id, payload_b64) VALUES ('{esc}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn get_merge_start(&self, id: &str) -> BoxFuture<'_, Result<Option<MergeStart>>> {
        let id = id.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&id);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("SELECT payload_b64 FROM conclave_merges WHERE id = '{esc}'"),
                )
                .await?;
            let Some(row) = res.rows.first() else {
                return Ok(None);
            };
            Ok(Some(Self::from_b64_json(&row[0])?))
        })
    }

    fn list_merge_starts(&self) -> BoxFuture<'_, Result<Vec<MergeStart>>> {
        Box::pin(async move {
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    "SELECT payload_b64 FROM conclave_merges ORDER BY id",
                )
                .await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(Self::from_b64_json(&row[0])?);
            }
            Ok(out)
        })
    }

    fn append_merge_event(&self, merge_id: &str, ev: MergeEvent) -> BoxFuture<'_, Result<()>> {
        let merge_id = merge_id.to_string();
        Box::pin(async move {
            let seq = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64);
            let esc = Self::sql_escape(&merge_id);
            let b64 = Self::b64_json(&ev)?;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_merge_events (seq, merge_id, payload_b64) VALUES ({seq}, '{esc}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn get_merge_events(&self, merge_id: &str) -> BoxFuture<'_, Result<Vec<MergeEvent>>> {
        let merge_id = merge_id.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&merge_id);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "SELECT payload_b64 FROM conclave_merge_events WHERE merge_id = '{esc}' ORDER BY seq"
                    ),
                )
                .await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(Self::from_b64_json(&row[0])?);
            }
            Ok(out)
        })
    }

    fn append_check(&self, check: CheckResult) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let seq = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64);
            let esc = Self::sql_escape(&check.branch);
            let b64 = Self::b64_json(&check)?;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_checks (seq, branch, payload_b64) VALUES ({seq}, '{esc}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn list_checks(&self, branch: Option<&str>) -> BoxFuture<'_, Result<Vec<CheckResult>>> {
        let branch = branch.map(str::to_string);
        Box::pin(async move {
            let sql = match branch {
                Some(b) => format!(
                    "SELECT payload_b64 FROM conclave_checks WHERE branch = '{}' ORDER BY seq",
                    Self::sql_escape(&b)
                ),
                None => "SELECT payload_b64 FROM conclave_checks ORDER BY seq".into(),
            };
            let res = self.sock.db_sql(&self.db_name, None, &sql).await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(Self::from_b64_json(&row[0])?);
            }
            Ok(out)
        })
    }
}
