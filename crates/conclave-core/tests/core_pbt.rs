use std::collections::BTreeMap;

use conclave_core::merge::{
    ConflictField, MergeEvent, MergeStatus, Resolution, SymbolMergeOutcome, compute_merge_start,
    finalize_merge_tree, find_lca, fold_merge, three_way_merge_symbol,
};
use conclave_core::model::{Commit, ContentHash, SymbolKey, SymbolKind, SymbolVersion, Tree};
use conclave_core::query::{DependencyGraph, SymbolQuery, partition_affected_tests};
use conclave_core::ts::{assemble_module, match_imported_symbols, parse_ts_module};

#[test]
fn test_ts_parse_assemble_roundtrip_and_import_splitting() {
    let src = r#"
import { b, a } from "./util";
import React from "react";

export function greet(name: string): string {
    return a(b(name));
}

export const VERSION = "1.0.0";
"#;
    let syms = parse_ts_module("src/app.ts", src).unwrap();
    // 3 split import bindings + 2 decls = 5 symbols!
    assert_eq!(syms.len(), 5);
    assert_eq!(
        syms.iter().filter(|s| s.kind == SymbolKind::Import).count(),
        3
    );
    let greet = syms.iter().find(|s| s.name == "greet").unwrap();
    assert!(greet.exported);
    assert!(greet.refs.contains(&"a".to_string()));
    assert!(greet.refs.contains(&"b".to_string()));

    let refs: Vec<&SymbolVersion> = syms.iter().collect();
    let assembled1 = assemble_module(&refs);
    let reparsed = parse_ts_module("src/app.ts", &assembled1).unwrap();
    let refs2: Vec<&SymbolVersion> = reparsed.iter().collect();
    let assembled2 = assemble_module(&refs2);
    assert_eq!(assembled1, assembled2, "assembly must be idempotent");
}

#[test]
fn test_rename_detection_preserves_symbol_key() {
    let mut store: BTreeMap<ContentHash, SymbolVersion> = BTreeMap::new();
    let initial = parse_ts_module(
        "src/math.ts",
        "export function add(x: number, y: number): number { return x + y; }",
    )
    .unwrap();
    let k1 = SymbolKey::new();
    let h1 = initial[0].hash();
    store.insert(h1.clone(), initial[0].clone());
    let mut tree = Tree::default();
    tree.symbols.insert(k1.clone(), h1);

    let renamed = parse_ts_module(
        "src/math.ts",
        "export function sum(x: number, y: number): number { return x + y; }",
    )
    .unwrap();
    let matched = match_imported_symbols("src/math.ts", renamed, &tree, |h| store.get(h).cloned());
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].0, k1, "rename must preserve SymbolKey");
    assert_eq!(matched[0].1.name, "sum");
}

#[test]
fn test_three_way_field_merge_rename_plus_body_edit_no_conflict() {
    let key = SymbolKey::new();
    let base = SymbolVersion {
        module: "src/a.ts".into(),
        order: 10,
        kind: SymbolKind::Function,
        name: "oldName".into(),
        text: "export function oldName() { return 1; }".into(),
        exported: true,
        refs: vec![],
        import_source: None,
    };
    // Ours renames the symbol (only `name` changed); theirs moves it to another module (`module` changed).
    let mut ours = base.clone();
    ours.name = "newName".into();
    let mut theirs = base.clone();
    theirs.module = "src/b.ts".into();

    match three_way_merge_symbol(&key, Some(&base), Some(&ours), Some(&theirs)) {
        SymbolMergeOutcome::Merged(Some(merged)) => {
            assert_eq!(merged.name, "newName");
            assert_eq!(merged.module, "src/b.ts");
        }
        other => panic!("expected clean field-level merge, got {other:?}"),
    }

    // Both edit text differently -> conflict on Text.
    let mut o2 = base.clone();
    o2.text = "export function oldName() { return 2; }".into();
    let mut t2 = base.clone();
    t2.text = "export function oldName() { return 3; }".into();
    match three_way_merge_symbol(&key, Some(&base), Some(&o2), Some(&t2)) {
        SymbolMergeOutcome::Conflict(c) => {
            assert_eq!(c.fields, vec![ConflictField::Text]);
        }
        other => panic!("expected text conflict, got {other:?}"),
    }
}

#[test]
fn test_merge_event_fold_lca_and_review_items() {
    let mut commits: BTreeMap<ContentHash, Commit> = BTreeMap::new();
    let mut syms: BTreeMap<ContentHash, SymbolVersion> = BTreeMap::new();

    let k_callee = SymbolKey::new();
    let k_caller = SymbolKey::new();
    let v_callee_base = parse_ts_module(
        "src/lib.ts",
        "export function calc(x: number) { return x; }",
    )
    .unwrap()
    .pop()
    .unwrap();
    let v_caller_base = parse_ts_module("src/app.ts", "export function run() { return calc(1); }")
        .unwrap()
        .pop()
        .unwrap();
    let mut base_tree = Tree::default();
    syms.insert(v_callee_base.hash(), v_callee_base.clone());
    syms.insert(v_caller_base.hash(), v_caller_base.clone());
    base_tree
        .symbols
        .insert(k_callee.clone(), v_callee_base.hash());
    base_tree
        .symbols
        .insert(k_caller.clone(), v_caller_base.hash());
    let c_base = Commit::create(base_tree.hash(), vec![], "init", "test", 1);
    commits.insert(c_base.id.clone(), c_base.clone());

    // Ours edits caller body; theirs changes callee signature (adds parameter `y`).
    let v_caller_ours = parse_ts_module("src/app.ts", "export function run() { return calc(42); }")
        .unwrap()
        .pop()
        .unwrap();
    let mut ours_tree = base_tree.clone();
    syms.insert(v_caller_ours.hash(), v_caller_ours.clone());
    ours_tree
        .symbols
        .insert(k_caller.clone(), v_caller_ours.hash());
    let c_ours = Commit::create(ours_tree.hash(), vec![c_base.id.clone()], "ours", "a", 2);
    commits.insert(c_ours.id.clone(), c_ours.clone());

    let v_callee_theirs = parse_ts_module(
        "src/lib.ts",
        "export function calc(x: number, y: number) { return x + y; }",
    )
    .unwrap()
    .pop()
    .unwrap();
    let mut theirs_tree = base_tree.clone();
    syms.insert(v_callee_theirs.hash(), v_callee_theirs.clone());
    theirs_tree
        .symbols
        .insert(k_callee.clone(), v_callee_theirs.hash());
    let c_theirs = Commit::create(
        theirs_tree.hash(),
        vec![c_base.id.clone()],
        "theirs",
        "b",
        3,
    );
    commits.insert(c_theirs.id.clone(), c_theirs.clone());

    let lca = find_lca(Some(&c_ours.id), Some(&c_theirs.id), |h| {
        commits.get(h).cloned()
    });
    assert_eq!(lca, Some(c_base.id.clone()));

    let (start, _extra) = compute_merge_start(
        "m-1".into(),
        "billing-api".into(),
        "feat".into(),
        "main".into(),
        lca,
        Some(c_ours.id.clone()),
        Some(c_theirs.id.clone()),
        &base_tree,
        &ours_tree,
        &theirs_tree,
        10,
        |h| syms.get(h).cloned(),
    );
    assert!(start.conflicts.is_empty());
    assert_eq!(
        start.review_items.len(),
        1,
        "caller review item must be emitted"
    );
    assert_eq!(start.review_items[0].caller_name, "run");

    let rev_id = start.review_items[0].id.clone();
    let state = fold_merge(
        start,
        &[MergeEvent::AckReview {
            review_id: rev_id,
            note: Some("checked".into()),
            timestamp_ms: 11,
        }],
    );
    assert_eq!(state.status, MergeStatus::Open);
    assert!(state.open_reviews().is_empty());
    assert!(state.is_ready_to_finish());
    let (final_tree, _) = finalize_merge_tree(&state).unwrap();
    assert_eq!(
        final_tree.symbols.get(&k_callee),
        Some(&v_callee_theirs.hash())
    );
    assert_eq!(
        final_tree.symbols.get(&k_caller),
        Some(&v_caller_ours.hash())
    );

    // Verify Resolution enum roundtrip via serde.
    let res_json = serde_json::to_string(&Resolution::TakeTheirs).unwrap();
    let res_back: Resolution = serde_json::from_str(&res_json).unwrap();
    assert_eq!(res_back, Resolution::TakeTheirs);
}

#[test]
fn test_dependency_graph_query_and_incremental_affected_tests() {
    let mut map = BTreeMap::new();
    let k_core = SymbolKey::new();
    let k_mid = SymbolKey::new();
    let k_test_a = SymbolKey::new();
    let k_test_b = SymbolKey::new();

    map.insert(
        k_core.clone(),
        parse_ts_module(
            "src/core.ts",
            "export function tax(n: number) { return n * 0.1; }",
        )
        .unwrap()
        .pop()
        .unwrap(),
    );
    map.insert(
        k_mid.clone(),
        parse_ts_module(
            "src/cart.ts",
            "export function checkout(n: number) { return n + tax(n); }",
        )
        .unwrap()
        .pop()
        .unwrap(),
    );
    map.insert(
        k_test_a.clone(),
        parse_ts_module(
            "src/cart.test.ts",
            "function testCheckout() { return checkout(10); }",
        )
        .unwrap()
        .pop()
        .unwrap(),
    );
    map.insert(
        k_test_b.clone(),
        parse_ts_module(
            "src/other.test.ts",
            "function testOther() { return 1 + 1; }",
        )
        .unwrap()
        .pop()
        .unwrap(),
    );

    let g = DependencyGraph::build(&map);
    let br = g.blast_radius(std::slice::from_ref(&k_core));
    assert!(br.contains(&k_mid));
    assert!(br.contains(&k_test_a));
    assert!(!br.contains(&k_test_b));

    let q = SymbolQuery::parse("kind:function callers-of:tax");
    let hits = q.execute(&map);
    let names: Vec<&str> = hits.iter().map(|(_, v)| v.name.as_str()).collect();
    assert!(names.contains(&"checkout"));
    assert!(names.contains(&"testCheckout"));
    assert!(!names.contains(&"testOther"));

    let (affected, skipped) = partition_affected_tests(&[k_core], &map);
    assert_eq!(affected, vec!["src/cart.test.ts".to_string()]);
    assert_eq!(skipped, vec!["src/other.test.ts".to_string()]);
}
