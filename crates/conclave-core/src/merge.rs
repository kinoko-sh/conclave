use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::model::{Commit, ContentHash, SymbolKey, SymbolVersion, Tree};
use crate::query::DependencyGraph;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictField {
    Module,
    Order,
    Name,
    Text,
    DeleteModify,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub key: SymbolKey,
    pub module: String,
    pub name: String,
    pub fields: Vec<ConflictField>,
    pub base: Option<SymbolVersion>,
    pub ours: Option<SymbolVersion>,
    pub theirs: Option<SymbolVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewItem {
    pub id: String,
    pub callee_key: SymbolKey,
    pub callee_name: String,
    pub caller_key: SymbolKey,
    pub caller_module: String,
    pub caller_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "choice", rename_all = "snake_case")]
pub enum Resolution {
    TakeOurs,
    TakeTheirs,
    TakeBase,
    Delete,
    Custom { version: SymbolVersion },
}

/// Immutable start record of a merge session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeStart {
    pub id: String,
    #[serde(default = "crate::model::default_repo_name")]
    pub repo: String,
    pub source_branch: String,
    pub target_branch: String,
    pub base_commit: Option<ContentHash>,
    pub ours_commit: Option<ContentHash>,
    pub theirs_commit: Option<ContentHash>,
    pub merged_tree: Tree,
    pub conflicts: Vec<MergeConflict>,
    pub review_items: Vec<ReviewItem>,
    pub created_at_ms: u64,
}

/// Append-only events folded onto `MergeStart` to derive live `MergeState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MergeEvent {
    Resolve {
        key: SymbolKey,
        resolution: Resolution,
        #[serde(default)]
        note: Option<String>,
        timestamp_ms: u64,
    },
    AckReview {
        review_id: String,
        #[serde(default)]
        note: Option<String>,
        timestamp_ms: u64,
    },
    AddNote {
        key: SymbolKey,
        note: String,
        timestamp_ms: u64,
    },
    Finish {
        commit_id: ContentHash,
        timestamp_ms: u64,
    },
    Abort {
        timestamp_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStatus {
    Open,
    Finished,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeState {
    pub start: MergeStart,
    pub status: MergeStatus,
    pub resolved: BTreeMap<SymbolKey, Resolution>,
    pub acked_reviews: BTreeMap<String, Option<String>>,
    pub notes: BTreeMap<SymbolKey, Vec<String>>,
    pub finish_commit: Option<ContentHash>,
}

impl MergeState {
    pub fn unresolved_conflicts(&self) -> Vec<&MergeConflict> {
        self.start
            .conflicts
            .iter()
            .filter(|c| !self.resolved.contains_key(&c.key))
            .collect()
    }

    pub fn open_reviews(&self) -> Vec<&ReviewItem> {
        self.start
            .review_items
            .iter()
            .filter(|r| !self.acked_reviews.contains_key(&r.id))
            .collect()
    }

    pub fn is_ready_to_finish(&self) -> bool {
        self.status == MergeStatus::Open && self.unresolved_conflicts().is_empty()
    }
}

/// Find the first Lowest Common Ancestor of `ours` and `theirs` via BFS.
pub fn find_lca<F>(
    ours: Option<&ContentHash>,
    theirs: Option<&ContentHash>,
    mut get_commit: F,
) -> Option<ContentHash>
where
    F: FnMut(&ContentHash) -> Option<Commit>,
{
    let (Some(o), Some(t)) = (ours, theirs) else {
        return None;
    };
    let mut ancestors_o = BTreeSet::new();
    let mut q = VecDeque::new();
    q.push_back(o.clone());
    while let Some(c) = q.pop_front() {
        if ancestors_o.insert(c.clone())
            && let Some(commit) = get_commit(&c)
        {
            for p in commit.parents {
                q.push_back(p);
            }
        }
    }
    let mut visited_t = BTreeSet::new();
    let mut qt = VecDeque::new();
    qt.push_back(t.clone());
    while let Some(c) = qt.pop_front() {
        if ancestors_o.contains(&c) {
            return Some(c);
        }
        if visited_t.insert(c.clone())
            && let Some(commit) = get_commit(&c)
        {
            for p in commit.parents {
                qt.push_back(p);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolMergeOutcome {
    Merged(Option<SymbolVersion>),
    Conflict(Box<MergeConflict>),
}

/// Pure 3-way per-symbol field-by-field merge (`module`, `order`, `name`, `text`).
pub fn three_way_merge_symbol(
    key: &SymbolKey,
    base: Option<&SymbolVersion>,
    ours: Option<&SymbolVersion>,
    theirs: Option<&SymbolVersion>,
) -> SymbolMergeOutcome {
    if ours == theirs {
        return SymbolMergeOutcome::Merged(ours.cloned());
    }
    if ours == base {
        return SymbolMergeOutcome::Merged(theirs.cloned());
    }
    if theirs == base {
        return SymbolMergeOutcome::Merged(ours.cloned());
    }

    // Both sides diverged from base.
    match (base, ours, theirs) {
        (Some(b), Some(o), Some(t)) => {
            let mut conflicts = Vec::new();
            let module = merge_field(
                &b.module,
                &o.module,
                &t.module,
                ConflictField::Module,
                &mut conflicts,
            );
            let order = merge_field(
                &b.order,
                &o.order,
                &t.order,
                ConflictField::Order,
                &mut conflicts,
            );
            let name = merge_field(
                &b.name,
                &o.name,
                &t.name,
                ConflictField::Name,
                &mut conflicts,
            );
            let text = merge_field(
                &b.text,
                &o.text,
                &t.text,
                ConflictField::Text,
                &mut conflicts,
            );

            if !conflicts.is_empty() {
                return SymbolMergeOutcome::Conflict(Box::new(MergeConflict {
                    key: key.clone(),
                    module: o.module.clone(),
                    name: o.name.clone(),
                    fields: conflicts,
                    base: Some(b.clone()),
                    ours: Some(o.clone()),
                    theirs: Some(t.clone()),
                }));
            }

            let exported = if o.exported == b.exported {
                t.exported
            } else {
                o.exported
            };
            let kind = if o.kind == b.kind { t.kind } else { o.kind };
            let import_source = if o.import_source == b.import_source {
                t.import_source.clone()
            } else {
                o.import_source.clone()
            };
            let refs = crate::ts::extract_refs(&text, &name);

            SymbolMergeOutcome::Merged(Some(SymbolVersion {
                module,
                order,
                kind,
                name,
                text,
                exported,
                refs,
                import_source,
            }))
        }
        _ => {
            // Delete-vs-modify or concurrent add-add with different content.
            let sample = ours.or(theirs).or(base);
            SymbolMergeOutcome::Conflict(Box::new(MergeConflict {
                key: key.clone(),
                module: sample.map(|s| s.module.clone()).unwrap_or_default(),
                name: sample.map(|s| s.name.clone()).unwrap_or_default(),
                fields: vec![ConflictField::DeleteModify],
                base: base.cloned(),
                ours: ours.cloned(),
                theirs: theirs.cloned(),
            }))
        }
    }
}

fn merge_field<T: Clone + PartialEq>(
    base: &T,
    ours: &T,
    theirs: &T,
    field: ConflictField,
    conflicts: &mut Vec<ConflictField>,
) -> T {
    if ours == theirs {
        ours.clone()
    } else if ours == base {
        theirs.clone()
    } else if theirs == base {
        ours.clone()
    } else {
        conflicts.push(field);
        ours.clone()
    }
}

/// Compute a 3-way merge across all symbols and non-code files, returning the immutable `MergeStart`
/// plus any newly synthesized `SymbolVersion`s that must be persisted to CAS.
#[allow(clippy::too_many_arguments)]
pub fn compute_merge_start<F>(
    merge_id: String,
    repo: String,
    source_branch: String,
    target_branch: String,
    base_commit: Option<ContentHash>,
    ours_commit: Option<ContentHash>,
    theirs_commit: Option<ContentHash>,
    base_tree: &Tree,
    ours_tree: &Tree,
    theirs_tree: &Tree,
    created_at_ms: u64,
    mut resolve_sym: F,
) -> (MergeStart, Vec<SymbolVersion>)
where
    F: FnMut(&ContentHash) -> Option<SymbolVersion>,
{
    let mut all_keys = BTreeSet::new();
    all_keys.extend(base_tree.symbols.keys().cloned());
    all_keys.extend(ours_tree.symbols.keys().cloned());
    all_keys.extend(theirs_tree.symbols.keys().cloned());

    let mut merged_tree = Tree::default();
    let mut conflicts = Vec::new();
    let mut synthesized = Vec::new();
    let mut resolved_merged_syms: BTreeMap<SymbolKey, SymbolVersion> = BTreeMap::new();
    let mut sig_changed_in_theirs: Vec<(SymbolKey, String)> = Vec::new();
    let mut touched_in_ours: BTreeSet<SymbolKey> = BTreeSet::new();

    for key in &all_keys {
        let bh = base_tree.symbols.get(key);
        let oh = ours_tree.symbols.get(key);
        let th = theirs_tree.symbols.get(key);
        if oh != bh {
            touched_in_ours.insert(key.clone());
        }

        // Fast path: unchanged or identical hashes without loading bodies.
        if oh == th {
            if let Some(h) = oh {
                merged_tree.symbols.insert(key.clone(), h.clone());
                if let Some(v) = resolve_sym(h) {
                    resolved_merged_syms.insert(key.clone(), v);
                }
            }
            continue;
        }
        if oh == bh {
            if let Some(h) = th {
                merged_tree.symbols.insert(key.clone(), h.clone());
                let tv = resolve_sym(h);
                let bv = bh.and_then(&mut resolve_sym);
                if let (Some(b), Some(t)) = (&bv, &tv)
                    && (b.name != t.name || b.signature_line() != t.signature_line())
                {
                    sig_changed_in_theirs.push((key.clone(), t.name.clone()));
                }
                if let Some(t) = tv {
                    resolved_merged_syms.insert(key.clone(), t);
                }
            } else if let Some(b) = bh.and_then(&mut resolve_sym) {
                sig_changed_in_theirs.push((key.clone(), b.name));
            }
            continue;
        }
        if th == bh {
            if let Some(h) = oh {
                merged_tree.symbols.insert(key.clone(), h.clone());
                if let Some(v) = resolve_sym(h) {
                    resolved_merged_syms.insert(key.clone(), v);
                }
            }
            continue;
        }

        let b_ver = bh.and_then(&mut resolve_sym);
        let o_ver = oh.and_then(&mut resolve_sym);
        let t_ver = th.and_then(&mut resolve_sym);

        match three_way_merge_symbol(key, b_ver.as_ref(), o_ver.as_ref(), t_ver.as_ref()) {
            SymbolMergeOutcome::Merged(Some(v)) => {
                let h = v.hash();
                merged_tree.symbols.insert(key.clone(), h);
                synthesized.push(v.clone());
                resolved_merged_syms.insert(key.clone(), v);
            }
            SymbolMergeOutcome::Merged(None) => {}
            SymbolMergeOutcome::Conflict(c) => {
                // Keep ours tentatively in merged_tree until resolved.
                if let Some(h) = oh {
                    merged_tree.symbols.insert(key.clone(), h.clone());
                }
                if let Some(o) = o_ver {
                    resolved_merged_syms.insert(key.clone(), o);
                }
                conflicts.push(*c);
            }
        }
    }

    // 3-way merge non-code files by ContentHash.
    let mut all_files = BTreeSet::new();
    all_files.extend(base_tree.files.keys().cloned());
    all_files.extend(ours_tree.files.keys().cloned());
    all_files.extend(theirs_tree.files.keys().cloned());
    for path in all_files {
        let b = base_tree.files.get(&path);
        let o = ours_tree.files.get(&path);
        let t = theirs_tree.files.get(&path);
        if o == t || t == b {
            if let Some(h) = o {
                merged_tree.files.insert(path, h.clone());
            }
        } else if o == b {
            if let Some(h) = t {
                merged_tree.files.insert(path, h.clone());
            }
        } else if let Some(h) = o {
            // Keep ours on raw file conflict.
            merged_tree.files.insert(path, h.clone());
        }
    }

    // Compute semantic ReviewItems: if `theirs` changed a callee's signature/name and `ours` has
    // a caller referencing it, emit a non-blocking review item.
    let graph = DependencyGraph::build(&resolved_merged_syms);
    let mut review_items = Vec::new();
    for (callee_key, callee_name) in sig_changed_in_theirs {
        for caller_key in graph.direct_callers(&callee_key) {
            if let Some(caller) = resolved_merged_syms.get(caller_key)
                && (touched_in_ours.contains(caller_key) || !conflicts.is_empty())
            {
                review_items.push(ReviewItem {
                    id: format!("rev:{}:{}", callee_key.0, caller_key.0),
                    callee_key: callee_key.clone(),
                    callee_name: callee_name.clone(),
                    caller_key: caller_key.clone(),
                    caller_module: caller.module.clone(),
                    caller_name: caller.name.clone(),
                    reason: format!(
                        "'{callee_name}' changed signature/name on '{source_branch}' while '{}' calls it",
                        caller.name
                    ),
                });
            }
        }
    }

    let start = MergeStart {
        id: merge_id,
        repo,
        source_branch,
        target_branch,
        base_commit,
        ours_commit,
        theirs_commit,
        merged_tree,
        conflicts,
        review_items,
        created_at_ms,
    };
    (start, synthesized)
}

/// Pure event-sourced fold of `MergeStart` + append-only `MergeEvent`s.
pub fn fold_merge(start: MergeStart, events: &[MergeEvent]) -> MergeState {
    let mut state = MergeState {
        start,
        status: MergeStatus::Open,
        resolved: BTreeMap::new(),
        acked_reviews: BTreeMap::new(),
        notes: BTreeMap::new(),
        finish_commit: None,
    };
    for ev in events {
        match ev {
            MergeEvent::Resolve {
                key,
                resolution,
                note,
                ..
            } => {
                state.resolved.insert(key.clone(), resolution.clone());
                if let Some(n) = note {
                    state.notes.entry(key.clone()).or_default().push(n.clone());
                }
            }
            MergeEvent::AckReview {
                review_id, note, ..
            } => {
                state.acked_reviews.insert(review_id.clone(), note.clone());
            }
            MergeEvent::AddNote { key, note, .. } => {
                state
                    .notes
                    .entry(key.clone())
                    .or_default()
                    .push(note.clone());
            }
            MergeEvent::Finish { commit_id, .. } => {
                state.status = MergeStatus::Finished;
                state.finish_commit = Some(commit_id.clone());
            }
            MergeEvent::Abort { .. } => {
                state.status = MergeStatus::Aborted;
            }
        }
    }
    state
}

/// Materialize the final merged `Tree` after all conflicts are resolved.
/// Returns `(final_tree, extra_versions_to_store)`.
pub fn finalize_merge_tree(state: &MergeState) -> Result<(Tree, Vec<SymbolVersion>), String> {
    if !state.is_ready_to_finish() {
        return Err(format!(
            "merge '{}' cannot finish: status={:?}, unresolved_conflicts={}",
            state.start.id,
            state.status,
            state.unresolved_conflicts().len()
        ));
    }
    let mut tree = state.start.merged_tree.clone();
    let mut extra = Vec::new();
    for conflict in &state.start.conflicts {
        let Some(res) = state.resolved.get(&conflict.key) else {
            return Err(format!("missing resolution for {}", conflict.key));
        };
        let chosen = match res {
            Resolution::TakeOurs => conflict.ours.clone(),
            Resolution::TakeTheirs => conflict.theirs.clone(),
            Resolution::TakeBase => conflict.base.clone(),
            Resolution::Delete => None,
            Resolution::Custom { version } => Some(version.clone()),
        };
        match chosen {
            Some(v) => {
                let h = v.hash();
                tree.symbols.insert(conflict.key.clone(), h);
                extra.push(v);
            }
            None => {
                tree.symbols.remove(&conflict.key);
            }
        }
    }
    Ok((tree, extra))
}
