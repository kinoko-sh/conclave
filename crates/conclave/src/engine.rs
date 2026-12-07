//! Conclave multi-repo VCS + Sandbox orchestration engine.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use conclave_core::merge::{
    MergeEvent, MergeStart, MergeState, Resolution, compute_merge_start, finalize_merge_tree,
    find_lca, fold_merge,
};
use conclave_core::model::{
    BranchState, CheckResult, Commit, ContentHash, EnvConfig, Repo, SymbolKey, SymbolVersion, Tree,
    is_valid_slug,
};
use conclave_core::query::{SymbolQuery, partition_affected_tests};
use conclave_core::ts::{
    assemble_module, is_ts_js_module, match_imported_symbols, parse_ts_module,
};
use serde::{Deserialize, Serialize};

use crate::alakir_sock::{
    AlakirSockClient, RawHttpResponse, SandboxDbAttach, SandboxExecRequest, SandboxStartRequest,
};
use crate::store::ConclaveStore;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSummary {
    pub repo: String,
    pub branch: String,
    pub modules_parsed: usize,
    pub symbols_written: usize,
    pub raw_files_written: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub key: SymbolKey,
    pub hash: ContentHash,
    pub version: SymbolVersion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvBuildSummary {
    pub repo: String,
    pub branch: String,
    pub layer_digest: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone)]
pub struct ConclaveEngine {
    pub store: Arc<dyn ConclaveStore>,
    pub sock: Option<AlakirSockClient>,
}

impl ConclaveEngine {
    pub async fn new(
        store: Arc<dyn ConclaveStore>,
        sock: Option<AlakirSockClient>,
    ) -> Result<Self> {
        Ok(Self { store, sock })
    }

    // ── Repositories ─────────────────────────────────────────────────────────

    pub async fn repo_list(&self) -> Result<Vec<Repo>> {
        self.store.list_repos().await
    }

    pub async fn repo_get(&self, repo: &str) -> Result<Repo> {
        self.store
            .get_repo(repo)
            .await?
            .ok_or_else(|| anyhow!("repo '{repo}' not found"))
    }

    pub async fn repo_create(
        &self,
        name: &str,
        description: Option<String>,
        github_remote: Option<String>,
    ) -> Result<Repo> {
        if !is_valid_slug(name) {
            bail!("invalid repo slug '{name}'");
        }
        if self.store.get_repo(name).await?.is_some() {
            bail!("repo '{name}' already exists");
        }
        let repo = Repo {
            name: name.to_string(),
            default_branch: "main".into(),
            description,
            github_remote,
            created_at_ms: now_ms(),
        };
        self.store.put_repo(repo.clone()).await?;
        self.store
            .put_branch(BranchState {
                repo: repo.name.clone(),
                name: repo.default_branch.clone(),
                head: None,
                working_tree: Tree::default(),
                env_layer: None,
                db_branch: Some("main".into()),
                preview_sandbox_id: None,
            })
            .await?;
        Ok(repo)
    }

    /// Return an existing repo (attaching `github_remote` if unset) or create it with `main`.
    pub async fn repo_ensure(
        &self,
        name: &str,
        description: Option<String>,
        github_remote: Option<String>,
    ) -> Result<Repo> {
        if let Some(mut existing) = self.store.get_repo(name).await? {
            if existing.github_remote.is_none() && github_remote.is_some() {
                existing.github_remote = github_remote;
                self.store.put_repo(existing.clone()).await?;
            }
            return Ok(existing);
        }
        self.repo_create(name, description, github_remote).await
    }

    pub async fn repo_delete(&self, name: &str) -> Result<()> {
        let _ = self.repo_get(name).await?;
        let branches = self.store.list_branches(name).await?;
        if let Some(sock) = &self.sock {
            for br in &branches {
                if let Some(sb_id) = &br.preview_sandbox_id {
                    let _ = sock.sandbox_stop(sb_id).await;
                }
                if let Some(env_cfg) = self.load_env_config(&br.working_tree).await
                    && let (Some(db), Some(db_br)) =
                        (env_cfg.db.as_deref(), br.db_branch.as_deref())
                    && db_br != "main"
                {
                    let _ = sock.db_delete_branch(db, db_br).await;
                }
            }
        }
        self.store.delete_repo(name).await?;
        Ok(())
    }

    // ── Branches ─────────────────────────────────────────────────────────────

    pub async fn branch_list(&self, repo: &str) -> Result<Vec<BranchState>> {
        let _ = self.repo_get(repo).await?;
        self.store.list_branches(repo).await
    }

    pub async fn branch_get(&self, repo: &str, name: &str) -> Result<BranchState> {
        self.store
            .get_branch(repo, name)
            .await?
            .ok_or_else(|| anyhow!("branch '{repo}/{name}' not found"))
    }

    pub async fn branch_create(&self, repo: &str, name: &str, from: &str) -> Result<BranchState> {
        if !is_valid_slug(name) {
            bail!("invalid branch name '{name}'");
        }
        let _ = self.repo_get(repo).await?;
        if self.store.get_branch(repo, name).await?.is_some() {
            bail!("branch '{repo}/{name}' already exists");
        }
        let parent = self.branch_get(repo, from).await?;
        let env_cfg = self.load_env_config(&parent.working_tree).await;
        let mut db_branch = None;
        if let (Some(sock), Some(db)) = (&self.sock, env_cfg.as_ref().and_then(|e| e.db.as_ref())) {
            let parent_db_br = parent.db_branch.as_deref().unwrap_or("main");
            let child_db_br = format!("{repo}--{name}");
            sock.db_create_branch(db, &child_db_br, parent_db_br)
                .await?;
            db_branch = Some(child_db_br);
        }
        let br = BranchState {
            repo: repo.to_string(),
            name: name.to_string(),
            head: parent.head.clone(),
            working_tree: parent.working_tree.clone(),
            env_layer: parent.env_layer.clone(),
            db_branch,
            preview_sandbox_id: None,
        };
        self.store.put_branch(br.clone()).await?;
        Ok(br)
    }

    pub async fn branch_delete(&self, repo: &str, name: &str) -> Result<()> {
        let repo_meta = self.repo_get(repo).await?;
        if name == repo_meta.default_branch {
            bail!(
                "cannot delete default branch '{}' of repo '{repo}'",
                repo_meta.default_branch
            );
        }
        let br = self.branch_get(repo, name).await?;
        if let Some(sock) = &self.sock {
            if let Some(sb_id) = &br.preview_sandbox_id {
                let _ = sock.sandbox_stop(sb_id).await;
            }
            if let Some(env_cfg) = self.load_env_config(&br.working_tree).await
                && let (Some(db), Some(db_br)) = (env_cfg.db.as_deref(), br.db_branch.as_deref())
                && db_br != "main"
            {
                let _ = sock.db_delete_branch(db, db_br).await;
            }
        }
        self.store.delete_branch(repo, name).await?;
        Ok(())
    }

    // ── Symbols & Files ──────────────────────────────────────────────────────

    /// Resolve every symbol in a `Tree` into an in-memory map.
    pub async fn resolve_tree_symbols(
        &self,
        tree: &Tree,
    ) -> Result<BTreeMap<SymbolKey, SymbolVersion>> {
        let mut out = BTreeMap::new();
        for (k, h) in &tree.symbols {
            if let Some(v) = self.store.get_symbol_version(h).await? {
                out.insert(k.clone(), v);
            }
        }
        Ok(out)
    }

    /// Import a map of `{ relative_path -> utf8_content }` into `repo/branch`'s working tree.
    /// TS/JS modules are parsed at symbol granularity with rename-preserving key matching;
    /// all other files (e.g. `package.json`, `.conclave/env.json`) are stored content-addressed in CAS.
    pub async fn import_files(
        &self,
        repo: &str,
        branch_name: &str,
        files: BTreeMap<String, String>,
    ) -> Result<ImportSummary> {
        let mut br = self.branch_get(repo, branch_name).await?;
        let existing_syms = self.resolve_tree_symbols(&br.working_tree).await?;
        let existing_by_hash: BTreeMap<ContentHash, SymbolVersion> = br
            .working_tree
            .symbols
            .iter()
            .filter_map(|(k, h)| existing_syms.get(k).map(|v| (h.clone(), v.clone())))
            .collect();

        let mut modules_parsed = 0usize;
        let mut symbols_written = 0usize;
        let mut raw_files_written = 0usize;

        for (path, content) in files {
            let clean = path
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string();
            if clean.is_empty() || clean.contains("..") {
                bail!("invalid relative path '{path}'");
            }
            if is_ts_js_module(&clean) {
                let parsed = parse_ts_module(&clean, &content).map_err(|e| anyhow!(e))?;
                let matched = match_imported_symbols(&clean, parsed, &br.working_tree, |h| {
                    existing_by_hash.get(h).cloned()
                });
                let new_keys: BTreeSet<SymbolKey> =
                    matched.iter().map(|(k, _)| k.clone()).collect();
                br.working_tree.symbols.retain(|k, _| {
                    existing_syms
                        .get(k)
                        .is_none_or(|v| v.module != clean || new_keys.contains(k))
                });
                for (key, ver) in matched {
                    let hash = self.store.put_symbol_version(&ver).await?;
                    br.working_tree.symbols.insert(key, hash);
                    symbols_written += 1;
                }
                modules_parsed += 1;
            } else {
                let hash = self.store.put_blob(content.into_bytes()).await?;
                br.working_tree.files.insert(clean, hash);
                raw_files_written += 1;
            }
        }

        self.store.put_branch(br).await?;
        Ok(ImportSummary {
            repo: repo.to_string(),
            branch: branch_name.to_string(),
            modules_parsed,
            symbols_written,
            raw_files_written,
        })
    }

    pub async fn symbol_get(
        &self,
        repo: &str,
        branch_name: &str,
        key: &SymbolKey,
    ) -> Result<SymbolEntry> {
        let br = self.branch_get(repo, branch_name).await?;
        let hash = br
            .working_tree
            .symbols
            .get(key)
            .ok_or_else(|| anyhow!("symbol '{key}' not found on '{repo}/{branch_name}'"))?
            .clone();
        let version = self
            .store
            .get_symbol_version(&hash)
            .await?
            .ok_or_else(|| anyhow!("missing symbol version {hash}"))?;
        Ok(SymbolEntry {
            key: key.clone(),
            hash,
            version,
        })
    }

    /// Create or update a single symbol by parsing its TypeScript/JavaScript source snippet.
    pub async fn symbol_put(
        &self,
        repo: &str,
        branch_name: &str,
        key: Option<SymbolKey>,
        module: &str,
        order: Option<u32>,
        text: &str,
    ) -> Result<SymbolEntry> {
        let mut br = self.branch_get(repo, branch_name).await?;
        let mut parsed = parse_ts_module(module, text).map_err(|e| anyhow!(e))?;
        if parsed.len() != 1 {
            bail!(
                "symbol_put expects exactly 1 top-level statement, got {}",
                parsed.len()
            );
        }
        let mut ver = parsed.remove(0);
        let target_key = key.unwrap_or_default();
        if let Some(ord) = order {
            ver.order = ord;
        } else if let Some(prev_h) = br.working_tree.symbols.get(&target_key)
            && let Some(prev) = self.store.get_symbol_version(prev_h).await?
        {
            ver.order = prev.order;
        } else {
            let syms = self.resolve_tree_symbols(&br.working_tree).await?;
            let max_ord = syms
                .values()
                .filter(|v| v.module == module)
                .map(|v| v.order)
                .max()
                .unwrap_or(0);
            ver.order = max_ord + 10;
        }
        let hash = self.store.put_symbol_version(&ver).await?;
        br.working_tree
            .symbols
            .insert(target_key.clone(), hash.clone());
        self.store.put_branch(br).await?;
        Ok(SymbolEntry {
            key: target_key,
            hash,
            version: ver,
        })
    }

    pub async fn symbol_delete(
        &self,
        repo: &str,
        branch_name: &str,
        key: &SymbolKey,
    ) -> Result<bool> {
        let mut br = self.branch_get(repo, branch_name).await?;
        let existed = br.working_tree.symbols.remove(key).is_some();
        if existed {
            self.store.put_branch(br).await?;
        }
        Ok(existed)
    }

    pub async fn symbol_query(
        &self,
        repo: &str,
        branch_name: &str,
        raw_query: &str,
    ) -> Result<Vec<SymbolEntry>> {
        let br = self.branch_get(repo, branch_name).await?;
        let syms = self.resolve_tree_symbols(&br.working_tree).await?;
        let q = SymbolQuery::parse(raw_query);
        let mut out = Vec::new();
        for (k, v) in q.execute(&syms) {
            if let Some(h) = br.working_tree.symbols.get(k) {
                out.push(SymbolEntry {
                    key: k.clone(),
                    hash: h.clone(),
                    version: v.clone(),
                });
            }
        }
        out.sort_by(|a, b| {
            a.version
                .module
                .cmp(&b.version.module)
                .then_with(|| a.version.order.cmp(&b.version.order))
                .then_with(|| a.version.name.cmp(&b.version.name))
        });
        Ok(out)
    }

    pub async fn assemble_branch_module(
        &self,
        repo: &str,
        branch_name: &str,
        module: &str,
    ) -> Result<String> {
        let br = self.branch_get(repo, branch_name).await?;
        let syms = self.resolve_tree_symbols(&br.working_tree).await?;
        let mod_syms: Vec<&SymbolVersion> = syms.values().filter(|v| v.module == module).collect();
        Ok(assemble_module(&mod_syms))
    }

    /// Assemble every module and raw file in `tree` into `{ path -> utf8_text }`.
    pub async fn assemble_all_files(&self, tree: &Tree) -> Result<BTreeMap<String, String>> {
        let syms = self.resolve_tree_symbols(tree).await?;
        let mut by_mod: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
        for v in syms.values() {
            by_mod.entry(v.module.as_str()).or_default().push(v);
        }
        let mut out = BTreeMap::new();
        for (m, list) in by_mod {
            out.insert(m.to_string(), assemble_module(&list));
        }
        for (path, hash) in &tree.files {
            if let Some(raw) = self.store.get_blob(hash).await? {
                out.insert(path.clone(), String::from_utf8_lossy(&raw).into_owned());
            }
        }
        Ok(out)
    }

    // ── Commits & History ────────────────────────────────────────────────────

    pub async fn commit(
        &self,
        repo: &str,
        branch_name: &str,
        message: &str,
        author: &str,
    ) -> Result<Commit> {
        let mut br = self.branch_get(repo, branch_name).await?;
        let tree_bytes = serde_json::to_vec(&br.working_tree)?;
        let tree_hash = self.store.put_blob(tree_bytes).await?;
        let parents = br.head.clone().into_iter().collect();
        let commit = Commit::create(tree_hash, parents, message, author, now_ms());
        self.store.put_commit(commit.clone()).await?;
        br.head = Some(commit.id.clone());
        self.store.put_branch(br).await?;
        Ok(commit)
    }

    pub async fn log(&self, repo: &str, branch_name: &str, limit: usize) -> Result<Vec<Commit>> {
        let br = self.branch_get(repo, branch_name).await?;
        let mut out = Vec::new();
        let mut cur = br.head;
        while let Some(cid) = cur {
            if out.len() >= limit {
                break;
            }
            let Some(c) = self.store.get_commit(&cid).await? else {
                break;
            };
            cur = c.parents.first().cloned();
            out.push(c);
        }
        Ok(out)
    }

    async fn load_commit_tree(&self, commit_id: Option<&ContentHash>) -> Result<Tree> {
        let Some(cid) = commit_id else {
            return Ok(Tree::default());
        };
        let Some(c) = self.store.get_commit(cid).await? else {
            return Ok(Tree::default());
        };
        let Some(raw) = self.store.get_blob(&c.tree).await? else {
            return Ok(Tree::default());
        };
        Ok(serde_json::from_slice(&raw)?)
    }

    async fn load_commit_graph(
        &self,
        seeds: &[ContentHash],
    ) -> Result<BTreeMap<ContentHash, Commit>> {
        let mut map = BTreeMap::new();
        let mut stack: Vec<ContentHash> = seeds.to_vec();
        while let Some(id) = stack.pop() {
            if map.contains_key(&id) {
                continue;
            }
            if let Some(c) = self.store.get_commit(&id).await? {
                for p in &c.parents {
                    stack.push(p.clone());
                }
                map.insert(id, c);
            }
        }
        Ok(map)
    }

    // ── Event-Sourced 3-Way Symbol Merges ────────────────────────────────────

    pub async fn merge_preview(
        &self,
        repo: &str,
        source: &str,
        target: &str,
    ) -> Result<MergeStart> {
        let (start, _) = self
            .compute_merge_internal("preview".into(), repo, source, target)
            .await?;
        Ok(start)
    }

    pub async fn merge_start(&self, repo: &str, source: &str, target: &str) -> Result<MergeState> {
        let merge_id = format!("m-{}", SymbolKey::new().0);
        let (start, extra) = self
            .compute_merge_internal(merge_id, repo, source, target)
            .await?;
        for v in &extra {
            self.store.put_symbol_version(v).await?;
        }
        self.store.put_merge_start(start.clone()).await?;
        Ok(fold_merge(start, &[]))
    }

    async fn compute_merge_internal(
        &self,
        merge_id: String,
        repo: &str,
        source: &str,
        target: &str,
    ) -> Result<(MergeStart, Vec<SymbolVersion>)> {
        let src_br = self.branch_get(repo, source).await?;
        let tgt_br = self.branch_get(repo, target).await?;
        let mut seeds = Vec::new();
        if let Some(h) = &tgt_br.head {
            seeds.push(h.clone());
        }
        if let Some(h) = &src_br.head {
            seeds.push(h.clone());
        }
        let commits = self.load_commit_graph(&seeds).await?;
        let base_commit = find_lca(tgt_br.head.as_ref(), src_br.head.as_ref(), |h| {
            commits.get(h).cloned()
        });
        let base_tree = self.load_commit_tree(base_commit.as_ref()).await?;

        let mut all_hashes = BTreeSet::new();
        all_hashes.extend(base_tree.symbols.values().cloned());
        all_hashes.extend(tgt_br.working_tree.symbols.values().cloned());
        all_hashes.extend(src_br.working_tree.symbols.values().cloned());
        let mut sym_map = BTreeMap::new();
        for h in all_hashes {
            if let Some(v) = self.store.get_symbol_version(&h).await? {
                sym_map.insert(h, v);
            }
        }

        let (start, extra) = compute_merge_start(
            merge_id,
            repo.to_string(),
            source.to_string(),
            target.to_string(),
            base_commit,
            tgt_br.head,
            src_br.head,
            &base_tree,
            &tgt_br.working_tree,
            &src_br.working_tree,
            now_ms(),
            |h| sym_map.get(h).cloned(),
        );
        Ok((start, extra))
    }

    pub async fn merge_status(&self, merge_id: &str) -> Result<MergeState> {
        let start = self
            .store
            .get_merge_start(merge_id)
            .await?
            .ok_or_else(|| anyhow!("merge '{merge_id}' not found"))?;
        let events = self.store.get_merge_events(merge_id).await?;
        Ok(fold_merge(start, &events))
    }

    pub async fn merge_list(&self, repo: Option<&str>) -> Result<Vec<MergeState>> {
        if let Some(r) = repo {
            let _ = self.repo_get(r).await?;
        }
        let starts = self.store.list_merge_starts(repo).await?;
        let mut out = Vec::with_capacity(starts.len());
        for s in starts {
            let evs = self.store.get_merge_events(&s.id).await?;
            out.push(fold_merge(s, &evs));
        }
        Ok(out)
    }

    pub async fn merge_resolve(
        &self,
        merge_id: &str,
        key: SymbolKey,
        resolution: Resolution,
        note: Option<String>,
    ) -> Result<MergeState> {
        let _ = self.merge_status(merge_id).await?;
        self.store
            .append_merge_event(
                merge_id,
                MergeEvent::Resolve {
                    key,
                    resolution,
                    note,
                    timestamp_ms: now_ms(),
                },
            )
            .await?;
        self.merge_status(merge_id).await
    }

    pub async fn merge_ack(
        &self,
        merge_id: &str,
        review_id: String,
        note: Option<String>,
    ) -> Result<MergeState> {
        let _ = self.merge_status(merge_id).await?;
        self.store
            .append_merge_event(
                merge_id,
                MergeEvent::AckReview {
                    review_id,
                    note,
                    timestamp_ms: now_ms(),
                },
            )
            .await?;
        self.merge_status(merge_id).await
    }

    pub async fn merge_finish(&self, merge_id: &str, author: &str) -> Result<Commit> {
        let state = self.merge_status(merge_id).await?;
        let (final_tree, extra) = finalize_merge_tree(&state).map_err(|e| anyhow!(e))?;
        for v in &extra {
            self.store.put_symbol_version(v).await?;
        }
        let tree_hash = self
            .store
            .put_blob(serde_json::to_vec(&final_tree)?)
            .await?;
        let mut parents = Vec::new();
        if let Some(o) = &state.start.ours_commit {
            parents.push(o.clone());
        }
        if let Some(t) = &state.start.theirs_commit
            && !parents.contains(t)
        {
            parents.push(t.clone());
        }
        let msg = format!(
            "Merge '{}' into '{}' ({})",
            state.start.source_branch, state.start.target_branch, state.start.id
        );
        let commit = Commit::create(tree_hash, parents, msg, author, now_ms());
        self.store.put_commit(commit.clone()).await?;

        let mut tgt = self
            .branch_get(&state.start.repo, &state.start.target_branch)
            .await?;
        tgt.head = Some(commit.id.clone());
        tgt.working_tree = final_tree;
        self.store.put_branch(tgt).await?;

        self.store
            .append_merge_event(
                merge_id,
                MergeEvent::Finish {
                    commit_id: commit.id.clone(),
                    timestamp_ms: now_ms(),
                },
            )
            .await?;
        Ok(commit)
    }

    // ── Alakir Ephemeral Sandboxes (ALSB Layers, Checks, Previews) ──────────

    async fn load_env_config(&self, tree: &Tree) -> Option<EnvConfig> {
        let h = tree.files.get(".conclave/env.json")?;
        let raw = self.store.get_blob(h).await.ok()??;
        serde_json::from_slice(&raw).ok()
    }

    /// Build & capture an immutable `ALSB\x01` dependency layer (e.g. `node_modules`) into Alakir
    /// S3 CAS via `/v1/sandbox/exec` (`capture_layer: true`), attaching the digest to `repo/branch`.
    pub async fn env_build(&self, repo: &str, branch_name: &str) -> Result<EnvBuildSummary> {
        let sock = self.sock.as_ref().ok_or_else(|| {
            anyhow!("ALAKIR_SOCK not configured; sandbox env_build requires Alakir runtime")
        })?;
        let mut br = self.branch_get(repo, branch_name).await?;
        let cfg = self
            .load_env_config(&br.working_tree)
            .await
            .ok_or_else(|| anyhow!("missing .conclave/env.json on '{repo}/{branch_name}'"))?;
        if cfg.setup.is_empty() {
            bail!(".conclave/env.json has empty 'setup' command");
        }
        let files = self.assemble_all_files(&br.working_tree).await?;
        let resp = sock
            .sandbox_exec(&SandboxExecRequest {
                cmd: cfg.setup,
                files,
                capture_layer: true,
                egress: cfg.egress,
                ..Default::default()
            })
            .await?;
        let stdout = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(&resp.stdout_b64)
                .unwrap_or_default(),
        )
        .into_owned();
        let stderr = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(&resp.stderr_b64)
                .unwrap_or_default(),
        )
        .into_owned();
        let layer_digest = resp
            .layer_digest
            .ok_or_else(|| anyhow!("env_build failed (exit {}): {stderr}", resp.exit_code))?;
        br.env_layer = Some(layer_digest.clone());
        self.store.put_branch(br).await?;
        Ok(EnvBuildSummary {
            repo: repo.to_string(),
            branch: branch_name.to_string(),
            layer_digest,
            exit_code: resp.exit_code,
            duration_ms: resp.timings.total_ms,
            stdout,
            stderr,
        })
    }

    /// Run incremental typecheck/tests for `repo/branch` inside an Alakir Ephemeral Sandbox mounting
    /// the branch's cached `ALSB\x01` env layer and passing `$CONCLAVE_TEST_FILES` for affected tests.
    pub async fn check_run(
        &self,
        repo: &str,
        branch_name: &str,
        cmd_override: Option<Vec<String>>,
    ) -> Result<CheckResult> {
        let sock = self.sock.as_ref().ok_or_else(|| {
            anyhow!("ALAKIR_SOCK not configured; sandbox check_run requires Alakir runtime")
        })?;
        let br = self.branch_get(repo, branch_name).await?;
        let cfg = self
            .load_env_config(&br.working_tree)
            .await
            .unwrap_or_default();
        let cmd = cmd_override
            .or_else(|| (!cfg.test.is_empty()).then(|| cfg.test.clone()))
            .or_else(|| (!cfg.check.is_empty()).then(|| cfg.check.clone()))
            .ok_or_else(|| {
                anyhow!("no check/test command provided or configured in .conclave/env.json")
            })?;

        let head_tree = self.load_commit_tree(br.head.as_ref()).await?;
        let syms = self.resolve_tree_symbols(&br.working_tree).await?;
        let mut changed_keys: Vec<SymbolKey> = br
            .working_tree
            .symbols
            .iter()
            .filter(|(k, h)| head_tree.symbols.get(*k) != Some(*h))
            .map(|(k, _)| k.clone())
            .collect();
        if changed_keys.is_empty() {
            changed_keys = syms.keys().cloned().collect();
        }
        let (affected_tests, skipped_tests) = partition_affected_tests(&changed_keys, &syms);

        let files = self.assemble_all_files(&br.working_tree).await?;
        let mut env = BTreeMap::new();
        env.insert("CONCLAVE_REPO".into(), repo.to_string());
        env.insert("CONCLAVE_BRANCH".into(), branch_name.to_string());
        env.insert("CONCLAVE_TEST_FILES".into(), affected_tests.join(" "));
        let layers = br.env_layer.clone().into_iter().collect();
        let db = cfg.db.map(|db_name| SandboxDbAttach {
            db: db_name,
            branch: br.db_branch.clone().unwrap_or_else(|| "main".into()),
        });

        let resp = sock
            .sandbox_exec(&SandboxExecRequest {
                cmd,
                env,
                layers,
                files,
                db,
                ..Default::default()
            })
            .await?;

        let stdout = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(&resp.stdout_b64)
                .unwrap_or_default(),
        )
        .into_owned();
        let stderr = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(&resp.stderr_b64)
                .unwrap_or_default(),
        )
        .into_owned();

        let result = CheckResult {
            repo: repo.to_string(),
            tree: br.working_tree.hash(),
            branch: branch_name.to_string(),
            ok: !resp.timed_out && resp.exit_code == 0,
            exit_code: resp.exit_code,
            timed_out: resp.timed_out,
            stdout,
            stderr,
            affected_tests,
            skipped_tests,
            duration_ms: resp.timings.total_ms,
            timestamp_ms: now_ms(),
        };
        self.store.append_check(result.clone()).await?;
        Ok(result)
    }

    /// Lazily start a live HTTP preview sandbox for `repo/branch` via `/v1/sandbox/start`, attaching
    /// its `ALSB\x01` env layer and its isolated Mini-Neon CoW DB branch.
    pub async fn preview_ensure(&self, repo: &str, branch_name: &str) -> Result<String> {
        let sock = self.sock.as_ref().ok_or_else(|| {
            anyhow!("ALAKIR_SOCK not configured; previews require Alakir runtime")
        })?;
        let mut br = self.branch_get(repo, branch_name).await?;
        if let Some(existing) = &br.preview_sandbox_id {
            return Ok(existing.clone());
        }
        let cfg = self
            .load_env_config(&br.working_tree)
            .await
            .ok_or_else(|| anyhow!("missing .conclave/env.json on '{repo}/{branch_name}'"))?;
        if cfg.start.is_empty() {
            bail!(".conclave/env.json has empty 'start' command");
        }
        let files = self.assemble_all_files(&br.working_tree).await?;
        let layers = br.env_layer.clone().into_iter().collect();
        let db = cfg.db.map(|db_name| SandboxDbAttach {
            db: db_name,
            branch: br.db_branch.clone().unwrap_or_else(|| "main".into()),
        });
        let started = sock
            .sandbox_start(&SandboxStartRequest {
                cmd: cfg.start,
                port: cfg.port,
                layers,
                files,
                idle_timeout_ms: 600_000,
                db,
                ..Default::default()
            })
            .await?;
        br.preview_sandbox_id = Some(started.id.clone());
        self.store.put_branch(br).await?;
        Ok(started.id)
    }

    pub async fn preview_proxy(
        &self,
        repo: &str,
        branch_name: &str,
        method: &str,
        sub_path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<RawHttpResponse> {
        let sock = self
            .sock
            .as_ref()
            .ok_or_else(|| anyhow!("ALAKIR_SOCK not configured"))?;
        let id = self.preview_ensure(repo, branch_name).await?;
        let resp = sock
            .sandbox_proxy_http(&id, method, sub_path, headers, body)
            .await?;
        if resp.status == 404 || resp.status == 502 {
            let mut br = self.branch_get(repo, branch_name).await?;
            br.preview_sandbox_id = None;
            self.store.put_branch(br).await?;
            let new_id = self.preview_ensure(repo, branch_name).await?;
            return sock
                .sandbox_proxy_http(&new_id, method, sub_path, headers, body)
                .await;
        }
        Ok(resp)
    }
}
