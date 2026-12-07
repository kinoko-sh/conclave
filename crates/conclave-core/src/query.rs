use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::model::{SymbolKey, SymbolKind, SymbolVersion};

/// Cross-module symbol dependency graph built from `SymbolVersion.refs`.
#[derive(Debug, Clone, Default)]
pub struct DependencyGraph {
    /// callee -> direct callers
    callers: BTreeMap<SymbolKey, BTreeSet<SymbolKey>>,
    /// caller -> direct callees
    callees: BTreeMap<SymbolKey, BTreeSet<SymbolKey>>,
}

impl DependencyGraph {
    pub fn build(symbols: &BTreeMap<SymbolKey, SymbolVersion>) -> Self {
        let mut by_name: BTreeMap<&str, Vec<&SymbolKey>> = BTreeMap::new();
        for (k, v) in symbols {
            if v.kind != SymbolKind::Import {
                by_name.entry(v.name.as_str()).or_default().push(k);
            }
        }
        let mut graph = Self::default();
        for (caller_key, caller_ver) in symbols {
            if caller_ver.kind == SymbolKind::Import {
                continue;
            }
            for r in &caller_ver.refs {
                if let Some(targets) = by_name.get(r.as_str()) {
                    for &callee_key in targets {
                        if callee_key != caller_key {
                            graph
                                .callers
                                .entry(callee_key.clone())
                                .or_default()
                                .insert(caller_key.clone());
                            graph
                                .callees
                                .entry(caller_key.clone())
                                .or_default()
                                .insert(callee_key.clone());
                        }
                    }
                }
            }
        }
        graph
    }

    pub fn direct_callers(&self, key: &SymbolKey) -> impl Iterator<Item = &SymbolKey> {
        self.callers.get(key).into_iter().flat_map(|s| s.iter())
    }

    pub fn direct_callees(&self, key: &SymbolKey) -> impl Iterator<Item = &SymbolKey> {
        self.callees.get(key).into_iter().flat_map(|s| s.iter())
    }

    /// Transitive blast radius (all symbols that directly or indirectly depend on `roots`).
    pub fn blast_radius(&self, roots: &[SymbolKey]) -> BTreeSet<SymbolKey> {
        let mut visited = BTreeSet::new();
        let mut q = VecDeque::new();
        for r in roots {
            if visited.insert(r.clone()) {
                q.push_back(r.clone());
            }
        }
        while let Some(cur) = q.pop_front() {
            for caller in self.direct_callers(&cur) {
                if visited.insert(caller.clone()) {
                    q.push_back(caller.clone());
                }
            }
        }
        visited
    }
}

/// Returns true if a module path is a test file (`.test.*`, `.spec.*`, `__tests__/`).
pub fn is_test_module(path: &str) -> bool {
    let lc = path.to_ascii_lowercase();
    lc.contains(".test.") || lc.contains(".spec.") || lc.contains("__tests__/")
}

/// Compute which test modules are reachable from `changed_keys` (need re-running) vs untouched
/// (safe to reuse cached results for).
pub fn partition_affected_tests(
    changed_keys: &[SymbolKey],
    symbols: &BTreeMap<SymbolKey, SymbolVersion>,
) -> (Vec<String>, Vec<String>) {
    let all_test_modules: BTreeSet<String> = symbols
        .values()
        .filter(|v| is_test_module(&v.module))
        .map(|v| v.module.clone())
        .collect();

    let graph = DependencyGraph::build(symbols);
    let impacted = graph.blast_radius(changed_keys);

    let mut affected = BTreeSet::new();
    for k in &impacted {
        if let Some(v) = symbols.get(k)
            && is_test_module(&v.module)
        {
            affected.insert(v.module.clone());
        }
    }
    let skipped: Vec<String> = all_test_modules.difference(&affected).cloned().collect();
    (affected.into_iter().collect(), skipped)
}

/// Structured symbol query (`kind:function module:src/auth callers-of:login exported:true`).
#[derive(Debug, Clone, Default)]
pub struct SymbolQuery {
    pub kind: Option<SymbolKind>,
    pub module_contains: Option<String>,
    pub name_contains: Option<String>,
    pub callers_of: Option<String>,
    pub callees_of: Option<String>,
    pub exported: Option<bool>,
}

impl SymbolQuery {
    pub fn parse(raw: &str) -> Self {
        let mut q = Self::default();
        for tok in raw.split_whitespace() {
            if let Some((k, v)) = tok.split_once(':') {
                match k.to_ascii_lowercase().as_str() {
                    "kind" => q.kind = SymbolKind::parse_filter(v),
                    "module" | "file" => q.module_contains = Some(v.to_string()),
                    "name" => q.name_contains = Some(v.to_string()),
                    "callers-of" | "callers" => q.callers_of = Some(v.to_string()),
                    "callees-of" | "callees" => q.callees_of = Some(v.to_string()),
                    "exported" => q.exported = Some(v == "true" || v == "1"),
                    _ => {}
                }
            } else if q.name_contains.is_none() {
                q.name_contains = Some(tok.to_string());
            }
        }
        q
    }

    pub fn execute<'a>(
        &self,
        symbols: &'a BTreeMap<SymbolKey, SymbolVersion>,
    ) -> Vec<(&'a SymbolKey, &'a SymbolVersion)> {
        let graph = if self.callers_of.is_some() || self.callees_of.is_some() {
            Some(DependencyGraph::build(symbols))
        } else {
            None
        };
        let allowed_callers: Option<BTreeSet<SymbolKey>> = self.callers_of.as_ref().map(|target| {
            let roots: Vec<SymbolKey> = symbols
                .iter()
                .filter(|(_, v)| v.name == *target)
                .map(|(k, _)| k.clone())
                .collect();
            let mut br = graph.as_ref().unwrap().blast_radius(&roots);
            for r in &roots {
                br.remove(r);
            }
            br
        });
        let allowed_callees: Option<BTreeSet<SymbolKey>> = self.callees_of.as_ref().map(|src| {
            let mut out = BTreeSet::new();
            for (k, v) in symbols {
                if v.name == *src {
                    for callee in graph.as_ref().unwrap().direct_callees(k) {
                        out.insert(callee.clone());
                    }
                }
            }
            out
        });

        symbols
            .iter()
            .filter(|(k, v)| {
                if let Some(kind) = self.kind
                    && v.kind != kind
                {
                    return false;
                }
                if let Some(ref m) = self.module_contains
                    && !v.module.contains(m.as_str())
                {
                    return false;
                }
                if let Some(ref n) = self.name_contains
                    && !v
                        .name
                        .to_ascii_lowercase()
                        .contains(&n.to_ascii_lowercase())
                {
                    return false;
                }
                if let Some(exp) = self.exported
                    && v.exported != exp
                {
                    return false;
                }
                if let Some(ref set) = allowed_callers
                    && !set.contains(*k)
                {
                    return false;
                }
                if let Some(ref set) = allowed_callees
                    && !set.contains(*k)
                {
                    return false;
                }
                true
            })
            .collect()
    }
}
