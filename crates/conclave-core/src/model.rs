use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Content-addressed SHA-256 digest (`sha256:<64 lowercase hex>`), directly compatible with Alakir CAS.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContentHash(pub String);

impl ContentHash {
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(7 + 64);
        hex.push_str("sha256:");
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Self(hex)
    }

    pub fn of_json<T: Serialize>(value: &T) -> Self {
        let bytes = serde_json::to_vec(value).expect("serialize canonical json");
        Self::of_bytes(&bytes)
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable ULID identifier for a symbol across renames, moves, and edits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SymbolKey(pub String);

impl SymbolKey {
    pub fn new() -> Self {
        Self(ulid::Ulid::generate().to_string())
    }
}

impl Default for SymbolKey {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SymbolKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Import,
    Function,
    Class,
    Interface,
    TypeAlias,
    Const,
    Enum,
    Statement,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Function => "function",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type_alias",
            Self::Const => "const",
            Self::Enum => "enum",
            Self::Statement => "statement",
        }
    }

    pub fn parse_filter(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "import" => Some(Self::Import),
            "function" | "fn" => Some(Self::Function),
            "class" => Some(Self::Class),
            "interface" => Some(Self::Interface),
            "type" | "type_alias" => Some(Self::TypeAlias),
            "const" | "var" | "let" => Some(Self::Const),
            "enum" => Some(Self::Enum),
            "statement" | "stmt" => Some(Self::Statement),
            _ => None,
        }
    }
}

/// Immutable, content-addressed version of a single top-level symbol or import binding.
/// The symbol's `name` lives inside the version so renames preserve its `SymbolKey`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolVersion {
    pub module: String,
    pub order: u32,
    pub kind: SymbolKind,
    pub name: String,
    pub text: String,
    #[serde(default)]
    pub exported: bool,
    /// Identifier references found in the symbol body (drives caller/callee & blast-radius graphs).
    #[serde(default)]
    pub refs: Vec<String>,
    /// For `SymbolKind::Import`, the module specifier string (e.g. `./auth`).
    #[serde(default)]
    pub import_source: Option<String>,
}

impl SymbolVersion {
    pub fn hash(&self) -> ContentHash {
        ContentHash::of_json(self)
    }

    /// Signature fingerprint (first non-empty line, trimmed) used to detect signature-changing edits
    /// that require reviewing callers on another branch.
    pub fn signature_line(&self) -> &str {
        self.text
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::trim)
            .unwrap_or("")
    }
}

/// Snapshot of a repository state: symbol keys -> version hashes, plus non-code files -> raw blob hashes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    #[serde(default)]
    pub symbols: BTreeMap<SymbolKey, ContentHash>,
    #[serde(default)]
    pub files: BTreeMap<String, ContentHash>,
}

impl Tree {
    pub fn hash(&self) -> ContentHash {
        ContentHash::of_json(self)
    }
}

/// Immutable commit object pointing to a `Tree` hash and 0..=2 parent commit hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: ContentHash,
    pub tree: ContentHash,
    #[serde(default)]
    pub parents: Vec<ContentHash>,
    pub message: String,
    #[serde(default)]
    pub author: String,
    pub timestamp_ms: u64,
}

impl Commit {
    pub fn create(
        tree: ContentHash,
        parents: Vec<ContentHash>,
        message: impl Into<String>,
        author: impl Into<String>,
        timestamp_ms: u64,
    ) -> Self {
        let message = message.into();
        let author = author.into();
        let id = ContentHash::of_json(&(&tree, &parents, &message, &author, timestamp_ms));
        Self {
            id,
            tree,
            parents,
            message,
            author,
            timestamp_ms,
        }
    }
}

/// Default repository slug used when a caller does not specify one explicitly.
pub const DEFAULT_REPO: &str = "default";

pub fn default_repo_name() -> String {
    DEFAULT_REPO.to_string()
}

fn default_branch_name() -> String {
    "main".to_string()
}

/// Validates repository and branch slugs (safe for URLs, SQL composite keys, and Mini-Neon names).
pub fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && !s.starts_with('-')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A Conclave repository hosting independent branches, merges, and sandbox checks while sharing
/// globally content-addressed immutable objects (symbols, commits, ALSB layers) in S3 CAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repo {
    pub name: String,
    #[serde(default = "default_branch_name")]
    pub default_branch: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Optional linked GitHub repository slug (`owner/repo`).
    #[serde(default)]
    pub github_remote: Option<String>,
    pub created_at_ms: u64,
}

/// Mutable branch pointer: head commit, working tree, cached sandbox env CAS layer, and optional DB branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchState {
    #[serde(default = "default_repo_name")]
    pub repo: String,
    pub name: String,
    #[serde(default)]
    pub head: Option<ContentHash>,
    #[serde(default)]
    pub working_tree: Tree,
    /// Captured Alakir CAS `ALSB\x01` layer digest (e.g. `node_modules` / deps) mounted into sandboxes.
    #[serde(default)]
    pub env_layer: Option<String>,
    /// Optional Mini-Neon CoW branch name attached to live previews & DB-backed checks.
    #[serde(default)]
    pub db_branch: Option<String>,
    /// Active Alakir Ephemeral Sandbox preview ID (if running).
    #[serde(default)]
    pub preview_sandbox_id: Option<String>,
}

/// Repository sandbox recipe stored in `.conclave/env.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvConfig {
    /// Command to run once to produce the reusable `ALSB\x01` dependency layer (e.g. `["npm","ci"]`).
    #[serde(default)]
    pub setup: Vec<String>,
    /// Typecheck / lint command (e.g. `["npx","tsc","--noEmit"]`).
    #[serde(default)]
    pub check: Vec<String>,
    /// Test command (optional `$CONCLAVE_TEST_FILES` env var receives space-separated affected test files).
    #[serde(default)]
    pub test: Vec<String>,
    /// Preview server command (listens on `$PORT`).
    #[serde(default)]
    pub start: Vec<String>,
    /// Preview server port (default `3000`).
    #[serde(default = "default_preview_port")]
    pub port: u16,
    /// Allowed outbound egress hosts during `setup` (empty during `check`/`test` = air-gapped).
    #[serde(default)]
    pub egress: Vec<String>,
    /// Optional Mini-Neon database name to branch & attach on previews.
    #[serde(default)]
    pub db: Option<String>,
}

fn default_preview_port() -> u16 {
    3000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    #[serde(default = "default_repo_name")]
    pub repo: String,
    pub tree: ContentHash,
    pub branch: String,
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub affected_tests: Vec<String>,
    pub skipped_tests: Vec<String>,
    pub duration_ms: u64,
    pub timestamp_ms: u64,
}
