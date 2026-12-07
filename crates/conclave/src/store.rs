//! Storage abstraction for Conclave:
//! - `MemoryStore`: instant in-memory backend for local dev & unit/integration tests.
//! - `AlakirStore`: native Alakir App backend — immutable objects (symbol versions, raw files,
//!   commits) live in globally deduplicated S3 CAS (`/v1/cas`), while repos, mutable branch
//!   pointers, merge logs, and check results live in Mini-Neon Postgres (`/v1/db/<db>/sql`).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use base64::Engine as _;
use conclave_core::merge::{MergeEvent, MergeStart};
use conclave_core::model::{BranchState, CheckResult, Commit, ContentHash, Repo, SymbolVersion};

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

    fn list_repos(&self) -> BoxFuture<'_, Result<Vec<Repo>>>;
    fn get_repo(&self, name: &str) -> BoxFuture<'_, Result<Option<Repo>>>;
    fn put_repo(&self, repo: Repo) -> BoxFuture<'_, Result<()>>;
    fn delete_repo(&self, name: &str) -> BoxFuture<'_, Result<bool>>;

    fn put_commit(&self, commit: Commit) -> BoxFuture<'_, Result<()>>;
    fn get_commit(&self, id: &ContentHash) -> BoxFuture<'_, Result<Option<Commit>>>;

    fn list_branches(&self, repo: &str) -> BoxFuture<'_, Result<Vec<BranchState>>>;
    fn get_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>>;
    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>>;
    fn delete_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<bool>>;

    fn put_merge_start(&self, start: MergeStart) -> BoxFuture<'_, Result<()>>;
    fn get_merge_start(&self, id: &str) -> BoxFuture<'_, Result<Option<MergeStart>>>;
    fn list_merge_starts(&self, repo: Option<&str>) -> BoxFuture<'_, Result<Vec<MergeStart>>>;
    fn append_merge_event(&self, merge_id: &str, ev: MergeEvent) -> BoxFuture<'_, Result<()>>;
    fn get_merge_events(&self, merge_id: &str) -> BoxFuture<'_, Result<Vec<MergeEvent>>>;

    fn append_check(&self, check: CheckResult) -> BoxFuture<'_, Result<()>>;
    fn list_checks(
        &self,
        repo: &str,
        branch: Option<&str>,
    ) -> BoxFuture<'_, Result<Vec<CheckResult>>>;
}

// ── In-Memory Store (tests & local dev) ──────────────────────────────────────

#[derive(Default)]
struct MemState {
    blobs: BTreeMap<ContentHash, Vec<u8>>,
    repos: BTreeMap<String, Repo>,
    commits: BTreeMap<ContentHash, Commit>,
    branches: BTreeMap<(String, String), BranchState>,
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

    fn list_repos(&self) -> BoxFuture<'_, Result<Vec<Repo>>> {
        Box::pin(async move { Ok(self.inner.read().unwrap().repos.values().cloned().collect()) })
    }

    fn get_repo(&self, name: &str) -> BoxFuture<'_, Result<Option<Repo>>> {
        let name = name.to_string();
        Box::pin(async move { Ok(self.inner.read().unwrap().repos.get(&name).cloned()) })
    }

    fn put_repo(&self, repo: Repo) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .repos
                .insert(repo.name.clone(), repo);
            Ok(())
        })
    }

    fn delete_repo(&self, name: &str) -> BoxFuture<'_, Result<bool>> {
        let name = name.to_string();
        Box::pin(async move {
            let mut g = self.inner.write().unwrap();
            g.branches.retain(|(r, _), _| r != &name);
            g.checks.retain(|c| c.repo != name);
            let merge_ids: Vec<String> = g
                .merges
                .iter()
                .filter(|(_, m)| m.repo == name)
                .map(|(id, _)| id.clone())
                .collect();
            for mid in merge_ids {
                g.merges.remove(&mid);
                g.merge_events.remove(&mid);
            }
            Ok(g.repos.remove(&name).is_some())
        })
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

    fn list_branches(&self, repo: &str) -> BoxFuture<'_, Result<Vec<BranchState>>> {
        let repo = repo.to_string();
        Box::pin(async move {
            Ok(self
                .inner
                .read()
                .unwrap()
                .branches
                .iter()
                .filter(|((r, _), _)| r == &repo)
                .map(|(_, b)| b.clone())
                .collect())
        })
    }

    fn get_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>> {
        let key = (repo.to_string(), name.to_string());
        Box::pin(async move { Ok(self.inner.read().unwrap().branches.get(&key).cloned()) })
    }

    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.inner
                .write()
                .unwrap()
                .branches
                .insert((branch.repo.clone(), branch.name.clone()), branch);
            Ok(())
        })
    }

    fn delete_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<bool>> {
        let key = (repo.to_string(), name.to_string());
        Box::pin(async move { Ok(self.inner.write().unwrap().branches.remove(&key).is_some()) })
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

    fn list_merge_starts(&self, repo: Option<&str>) -> BoxFuture<'_, Result<Vec<MergeStart>>> {
        let repo = repo.map(str::to_string);
        Box::pin(async move {
            Ok(self
                .inner
                .read()
                .unwrap()
                .merges
                .values()
                .filter(|m| repo.as_deref().is_none_or(|r| m.repo == r))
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

    fn list_checks(
        &self,
        repo: &str,
        branch: Option<&str>,
    ) -> BoxFuture<'_, Result<Vec<CheckResult>>> {
        let repo = repo.to_string();
        let branch = branch.map(str::to_string);
        Box::pin(async move {
            let guard = self.inner.read().unwrap();
            Ok(guard
                .checks
                .iter()
                .filter(|c| c.repo == repo && branch.as_deref().is_none_or(|b| c.branch == b))
                .cloned()
                .collect())
        })
    }
}

// ── Alakir Primitive Store (S3 CAS + Mini-Neon Postgres via ALAKIR_SOCK) ─────

/// Stores immutable blobs in Alakir S3 CAS (`/v1/cas`) and structured VCS state
/// (repos, branches, commits, merge logs, check results) in Mini-Neon Postgres (`/v1/db/<db>/sql`).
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
            "CREATE TABLE IF NOT EXISTS conclave_repos (name TEXT PRIMARY KEY, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_branches (id TEXT PRIMARY KEY, repo TEXT NOT NULL, name TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_commits (id TEXT PRIMARY KEY, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_merges (id TEXT PRIMARY KEY, repo TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_merge_events (seq BIGINT PRIMARY KEY, merge_id TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS conclave_checks (seq BIGINT PRIMARY KEY, repo TEXT NOT NULL, branch TEXT NOT NULL, payload_b64 TEXT NOT NULL)",
        ] {
            self.sock.db_sql(&self.db_name, None, ddl).await?;
        }
        Ok(())
    }

    fn sql_escape(s: &str) -> String {
        s.replace('\'', "''")
    }

    fn branch_pk(repo: &str, name: &str) -> String {
        format!("{repo}/{name}")
    }

    /// Persist any structured record in S3 CAS and return a compact `cas:sha256:...` pointer
    /// so every Mini-Neon Postgres row stays well under its 4 KiB heap page limit.
    async fn put_payload<T: serde::Serialize>(&self, v: &T) -> Result<String> {
        let raw = serde_json::to_vec(v)?;
        let hash = self.put_blob(raw).await?;
        Ok(format!("cas:{}", hash.0))
    }

    /// Decode a `cas:sha256:...` pointer via S3 CAS (falling back to legacy inline base64 JSON).
    async fn load_payload<T: serde::de::DeserializeOwned>(
        &self,
        val: &serde_json::Value,
    ) -> Result<T> {
        let s = val
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("expected payload string column"))?;
        if let Some(digest) = s.strip_prefix("cas:") {
            let raw = self
                .get_blob(&ContentHash(digest.to_string()))
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing CAS payload blob {digest}"))?;
            return Ok(serde_json::from_slice(&raw)?);
        }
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

    fn list_repos(&self) -> BoxFuture<'_, Result<Vec<Repo>>> {
        Box::pin(async move {
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    "SELECT payload_b64 FROM conclave_repos ORDER BY name",
                )
                .await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(self.load_payload(&row[0]).await?);
            }
            Ok(out)
        })
    }

    fn get_repo(&self, name: &str) -> BoxFuture<'_, Result<Option<Repo>>> {
        let name = name.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&name);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("SELECT payload_b64 FROM conclave_repos WHERE name = '{esc}'"),
                )
                .await?;
            let Some(row) = res.rows.first() else {
                return Ok(None);
            };
            Ok(Some(self.load_payload(&row[0]).await?))
        })
    }

    fn put_repo(&self, repo: Repo) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = self.put_payload(&repo).await?;
            let esc = Self::sql_escape(&repo.name);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_repos WHERE name = '{esc}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_repos (name, payload_b64) VALUES ('{esc}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn delete_repo(&self, name: &str) -> BoxFuture<'_, Result<bool>> {
        let name = name.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&name);
            let merges = self.list_merge_starts(Some(&name)).await?;
            for m in merges {
                let mid = Self::sql_escape(&m.id);
                let _ = self
                    .sock
                    .db_sql(
                        &self.db_name,
                        None,
                        &format!("DELETE FROM conclave_merge_events WHERE merge_id = '{mid}'"),
                    )
                    .await;
            }
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_merges WHERE repo = '{esc}'"),
                )
                .await;
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_checks WHERE repo = '{esc}'"),
                )
                .await;
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_branches WHERE repo = '{esc}'"),
                )
                .await;
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_repos WHERE name = '{esc}'"),
                )
                .await?;
            Ok(res.rows_affected > 0)
        })
    }

    fn put_commit(&self, commit: Commit) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = self.put_payload(&commit).await?;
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
            Ok(Some(self.load_payload(&row[0]).await?))
        })
    }

    fn list_branches(&self, repo: &str) -> BoxFuture<'_, Result<Vec<BranchState>>> {
        let repo = repo.to_string();
        Box::pin(async move {
            let esc = Self::sql_escape(&repo);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "SELECT payload_b64 FROM conclave_branches WHERE repo = '{esc}' ORDER BY name"
                    ),
                )
                .await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(self.load_payload(&row[0]).await?);
            }
            Ok(out)
        })
    }

    fn get_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<Option<BranchState>>> {
        let pk = Self::branch_pk(repo, name);
        Box::pin(async move {
            let esc = Self::sql_escape(&pk);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("SELECT payload_b64 FROM conclave_branches WHERE id = '{esc}'"),
                )
                .await?;
            let Some(row) = res.rows.first() else {
                return Ok(None);
            };
            Ok(Some(self.load_payload(&row[0]).await?))
        })
    }

    fn put_branch(&self, branch: BranchState) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = self.put_payload(&branch).await?;
            let pk = Self::sql_escape(&Self::branch_pk(&branch.repo, &branch.name));
            let repo = Self::sql_escape(&branch.repo);
            let name = Self::sql_escape(&branch.name);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_branches WHERE id = '{pk}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_branches (id, repo, name, payload_b64) VALUES ('{pk}', '{repo}', '{name}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn delete_branch(&self, repo: &str, name: &str) -> BoxFuture<'_, Result<bool>> {
        let pk = Self::branch_pk(repo, name);
        Box::pin(async move {
            let esc = Self::sql_escape(&pk);
            let res = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_branches WHERE id = '{esc}'"),
                )
                .await?;
            Ok(res.rows_affected > 0)
        })
    }

    fn put_merge_start(&self, start: MergeStart) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let b64 = self.put_payload(&start).await?;
            let id = Self::sql_escape(&start.id);
            let repo = Self::sql_escape(&start.repo);
            let _ = self
                .sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!("DELETE FROM conclave_merges WHERE id = '{id}'"),
                )
                .await;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_merges (id, repo, payload_b64) VALUES ('{id}', '{repo}', '{b64}')"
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
            Ok(Some(self.load_payload(&row[0]).await?))
        })
    }

    fn list_merge_starts(&self, repo: Option<&str>) -> BoxFuture<'_, Result<Vec<MergeStart>>> {
        let repo = repo.map(str::to_string);
        Box::pin(async move {
            let sql = match repo {
                Some(r) => format!(
                    "SELECT payload_b64 FROM conclave_merges WHERE repo = '{}' ORDER BY id",
                    Self::sql_escape(&r)
                ),
                None => "SELECT payload_b64 FROM conclave_merges ORDER BY id".into(),
            };
            let res = self.sock.db_sql(&self.db_name, None, &sql).await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(self.load_payload(&row[0]).await?);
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
            let b64 = self.put_payload(&ev).await?;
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
                out.push(self.load_payload(&row[0]).await?);
            }
            Ok(out)
        })
    }

    fn append_check(&self, check: CheckResult) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let seq = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64);
            let repo = Self::sql_escape(&check.repo);
            let branch = Self::sql_escape(&check.branch);
            let b64 = self.put_payload(&check).await?;
            self.sock
                .db_sql(
                    &self.db_name,
                    None,
                    &format!(
                        "INSERT INTO conclave_checks (seq, repo, branch, payload_b64) VALUES ({seq}, '{repo}', '{branch}', '{b64}')"
                    ),
                )
                .await?;
            Ok(())
        })
    }

    fn list_checks(
        &self,
        repo: &str,
        branch: Option<&str>,
    ) -> BoxFuture<'_, Result<Vec<CheckResult>>> {
        let repo = repo.to_string();
        let branch = branch.map(str::to_string);
        Box::pin(async move {
            let esc_repo = Self::sql_escape(&repo);
            let sql = match branch {
                Some(b) => format!(
                    "SELECT payload_b64 FROM conclave_checks WHERE repo = '{esc_repo}' AND branch = '{}' ORDER BY seq",
                    Self::sql_escape(&b)
                ),
                None => format!(
                    "SELECT payload_b64 FROM conclave_checks WHERE repo = '{esc_repo}' ORDER BY seq"
                ),
            };
            let res = self.sock.db_sql(&self.db_name, None, &sql).await?;
            let mut out = Vec::with_capacity(res.rows.len());
            for row in &res.rows {
                out.push(self.load_payload(&row[0]).await?);
            }
            Ok(out)
        })
    }
}
