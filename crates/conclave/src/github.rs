//! GitHub import & push helpers backed by `git` subprocesses.
//!
//! - `github_import`: shallow-clones a GitHub repo/ref, imports every non-ignored text file into
//!   Conclave (TS/JS at symbol granularity, other files in CAS), and creates one commit.
//! - `github_push`: exports the branch's assembled tree onto a GitHub branch (non-forced push) and
//!   optionally opens a Pull Request via `gh` when `pr` target branch is specified.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::engine::ConclaveEngine;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubImportResult {
    pub repo: String,
    pub github_repo: String,
    pub git_ref: String,
    pub git_sha: String,
    pub branch: String,
    pub modules_parsed: usize,
    pub symbols_written: usize,
    pub raw_files_written: usize,
    pub commit_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubPushResult {
    pub repo: String,
    pub github_repo: String,
    pub branch: String,
    pub git_sha: String,
    pub pr_url: Option<String>,
}

/// Normalize `"owner/repo"` or `"https://github.com/owner/repo(.git)"` into `(slug, clone_url)`.
pub fn normalize_github_repo(raw: &str, token: Option<&str>) -> Result<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/').trim_end_matches(".git");
    let slug = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest.to_string()
    } else {
        trimmed.to_string()
    };
    let mut parts = slug.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("invalid GitHub repository '{raw}' (expected 'owner/repo' or github.com URL)");
    };
    if owner.is_empty()
        || repo.is_empty()
        || owner.contains("..")
        || repo.contains("..")
        || owner.contains('@')
        || repo.contains('@')
    {
        bail!("invalid GitHub repository slug '{slug}'");
    }
    let url = match token.filter(|t| !t.is_empty()) {
        Some(tok) => format!("https://x-access-token:{tok}@github.com/{owner}/{repo}.git"),
        None => format!("https://github.com/{owner}/{repo}.git"),
    };
    Ok((format!("{owner}/{repo}"), url))
}

struct TempWorkDir(PathBuf);

impl TempWorkDir {
    fn new(prefix: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "conclave-{prefix}-{}",
            conclave_core::model::SymbolKey::new().0
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub async fn github_import(
    engine: &ConclaveEngine,
    repo_opt: Option<&str>,
    repo_raw: &str,
    git_ref: &str,
    target_branch: &str,
    token: Option<&str>,
) -> Result<GithubImportResult> {
    let env_token = std::env::var("GITHUB_TOKEN").ok();
    let effective_token = token.or(env_token.as_deref());
    let (slug, url) = normalize_github_repo(repo_raw, effective_token)?;
    let conclave_repo = repo_opt.unwrap_or_else(|| slug.rsplit('/').next().unwrap_or(&slug));
    let tmp = TempWorkDir::new("gh-import")?;

    let status = Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--branch",
            git_ref,
            &url,
            tmp.0.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("spawn git clone")?;
    if !status.status.success() {
        bail!(
            "git clone {slug}@{git_ref} failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        );
    }

    let rev = Command::new("git")
        .args(["-C", tmp.0.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .await?;
    let git_sha = String::from_utf8_lossy(&rev.stdout).trim().to_string();

    let mut files = BTreeMap::new();
    collect_repo_files(&tmp.0, &tmp.0, &mut files)?;

    engine
        .repo_ensure(conclave_repo, None, Some(slug.clone()))
        .await?;
    if engine
        .branch_get(conclave_repo, target_branch)
        .await
        .is_err()
    {
        engine
            .branch_create(conclave_repo, target_branch, "main")
            .await?;
    }
    let summary = engine
        .import_files(conclave_repo, target_branch, files)
        .await?;
    let commit = engine
        .commit(
            conclave_repo,
            target_branch,
            &format!(
                "Import {slug}@{git_ref} ({})",
                &git_sha[..git_sha.len().min(12)]
            ),
            "github_import",
        )
        .await?;

    Ok(GithubImportResult {
        repo: conclave_repo.to_string(),
        github_repo: slug,
        git_ref: git_ref.to_string(),
        git_sha,
        branch: target_branch.to_string(),
        modules_parsed: summary.modules_parsed,
        symbols_written: summary.symbols_written,
        raw_files_written: summary.raw_files_written,
        commit_id: commit.id.0,
    })
}

pub struct GithubPushParams<'a> {
    pub repo: &'a str,
    pub url: Option<&'a str>,
    pub branch: &'a str,
    pub remote_branch: &'a str,
    pub pr_base: Option<&'a str>,
    pub message: Option<&'a str>,
    pub token: Option<&'a str>,
}

pub async fn github_push(
    engine: &ConclaveEngine,
    params: GithubPushParams<'_>,
) -> Result<GithubPushResult> {
    let GithubPushParams {
        repo,
        url: repo_raw_opt,
        branch,
        remote_branch,
        pr_base,
        message,
        token,
    } = params;
    let repo_meta = engine.repo_get(repo).await?;
    let repo_raw = repo_raw_opt
        .or(repo_meta.github_remote.as_deref())
        .ok_or_else(|| anyhow!("missing 'url' and repo '{repo}' has no linked github_remote"))?;
    let env_token = std::env::var("GITHUB_TOKEN").ok();
    let effective_token = token.or(env_token.as_deref());
    let (slug, url) = normalize_github_repo(repo_raw, effective_token)?;
    let br = engine.branch_get(repo, branch).await?;
    let files = engine.assemble_all_files(&br.working_tree).await?;

    let tmp = TempWorkDir::new("gh-push")?;
    let clone_out = Command::new("git")
        .args(["clone", "--depth", "1", &url, tmp.0.to_str().unwrap()])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("spawn git clone for push")?;
    if !clone_out.status.success() {
        bail!(
            "git clone {slug} failed: {}",
            String::from_utf8_lossy(&clone_out.stderr).trim()
        );
    }

    let dir_s = tmp.0.to_str().unwrap();
    // Create/switch to remote_branch (fetching if it already exists remotely, never force-pushing).
    let _ = Command::new("git")
        .args(["-C", dir_s, "fetch", "origin", remote_branch])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await;
    let checkout_existing = Command::new("git")
        .args(["-C", dir_s, "checkout", "-B", remote_branch, "FETCH_HEAD"])
        .output()
        .await?;
    if !checkout_existing.status.success() {
        let co_new = Command::new("git")
            .args(["-C", dir_s, "checkout", "-B", remote_branch])
            .output()
            .await?;
        if !co_new.status.success() {
            bail!(
                "git checkout -B {remote_branch} failed: {}",
                String::from_utf8_lossy(&co_new.stderr)
            );
        }
    }

    // Clear tracked working tree files (preserving `.git`) and materialize Conclave's assembled files.
    for ent in fs::read_dir(&tmp.0)? {
        let ent = ent?;
        if ent.file_name() == ".git" {
            continue;
        }
        let p = ent.path();
        if p.is_dir() {
            fs::remove_dir_all(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
    }
    for (rel, content) in &files {
        let target = tmp.0.join(rel);
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&target, content)?;
    }

    let _ = Command::new("git")
        .args(["-C", dir_s, "add", "-A"])
        .output()
        .await?;
    let commit_msg = message
        .map(str::to_string)
        .unwrap_or_else(|| format!("conclave: sync branch '{branch}'"));
    let _ = Command::new("git")
        .args([
            "-C",
            dir_s,
            "-c",
            "user.name=Conclave",
            "-c",
            "user.email=conclave@alakir.local",
            "commit",
            "-m",
            &commit_msg,
        ])
        .output()
        .await?;

    let push = Command::new("git")
        .args([
            "-C",
            dir_s,
            "push",
            "origin",
            &format!("HEAD:{remote_branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await?;
    if !push.status.success() {
        bail!(
            "git push {slug} {remote_branch} failed (non-forced): {}",
            String::from_utf8_lossy(&push.stderr).trim()
        );
    }

    let rev = Command::new("git")
        .args(["-C", dir_s, "rev-parse", "HEAD"])
        .output()
        .await?;
    let git_sha = String::from_utf8_lossy(&rev.stdout).trim().to_string();

    let pr_url = if let Some(base) = pr_base {
        let pr = Command::new("gh")
            .args([
                "pr",
                "create",
                "--repo",
                &slug,
                "--base",
                base,
                "--head",
                remote_branch,
                "--title",
                &commit_msg,
                "--body",
                &format!("Synced from Conclave branch `{branch}`."),
            ])
            .output()
            .await
            .map_err(|e| anyhow!("run gh pr create: {e}"))?;
        if pr.status.success() {
            Some(String::from_utf8_lossy(&pr.stdout).trim().to_string())
        } else {
            None
        }
    } else {
        None
    };

    Ok(GithubPushResult {
        repo: repo.to_string(),
        github_repo: slug,
        branch: remote_branch.to_string(),
        git_sha,
        pr_url,
    })
}

fn collect_repo_files(base: &Path, cur: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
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
            collect_repo_files(base, &path, out)?;
        } else if path.is_file() {
            let meta = fs::metadata(&path)?;
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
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
